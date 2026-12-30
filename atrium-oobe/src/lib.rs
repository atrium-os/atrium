//! `atrium-oobe` — Atrium OS First-Boot OOBE, Headless Sealing & Recovery CLI,
//! 15 s Trusted GPU Trial Sheet, and RC-Stage GPU Boot Decision CLI
//! (`docs/spec/conditor.md` §4.3 & §6.2).

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod boot_decide;
pub mod cli;
pub mod first_boot;
pub mod gpu_trial_sheet;
pub mod oobe_config;
pub mod provision;
pub mod restore;

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    use atrium_chrome::APP_MARK_SIZE;
    use ostiarius::gpu_trial::{
        GpuBootDecision, GpuTrialLatch, GpuTrialState, PREVIOUS_TRIAL_UNCONFIRMED_REASON,
    };
    use ostiarius::recovery::{
        decode_recovery_code, derive_recovery_key, derive_recovery_key_from_code, hkdf_sha256,
        RecoverySecret, RECOVERY_KEY_HKDF_INFO,
    };
    use pergola::event::{Event, Key, KeyEventKind, Modifiers};
    use pergola::geom::{Point, Rect};
    use pergola::node::Node;
    use pergola::text_edit::TextEdit;
    use pergola::theme::{font, type_size, Semantic};
    use pergola::widgets::{phosphor, Check};

    use crate::boot_decide::{format_boot_decision, run_gpu_boot_decide};
    use crate::cli::{parse_args, CliError, Command, USAGE};
    use crate::first_boot::{
        build_first_boot_app, first_boot_layout, read_secret_file, run_first_boot_cli,
        run_recover_cli, validate_passcode, DefaultRecoveryHooks, DemoEnrollmentBackend, OobeStep,
        PasscodeStrength, MAX_PASSCODE_LEN, MAX_RECOVERY_FILE_BYTES,
    };
    use crate::gpu_trial_sheet::{
        arm_gpu_trial, build_gpu_trial_app, sheet_layout, DemoGpuTrialBackend, GpuTrialArmError,
        GpuTrialOutcome, LatchGpuTrialBackend, EXIT_CONFIRMED, EXIT_REVERTED, SHEET_H, SHEET_W,
    };
    use crate::oobe_config::{
        parse_oobe_pending, read_oobe_pending, remove_oobe_pending, OobeConfigError, TpmTier,
    };

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "atrium-oobe-test-{}-{}-{n}",
            std::process::id(),
            tag
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn count_atlas_pages<V: pergola::View>(app: &pergola::App<V>) -> BTreeSet<(String, u32)> {
        let mut pages = BTreeSet::new();
        for (_, node) in app.tree().iter() {
            if let Node::Text { style, .. } = node {
                let sz = (style.size * 10.0).round() as u32;
                pages.insert((style.family.clone(), sz));
            }
        }
        pages
    }

    fn count_accent_cta_rects<V: pergola::View>(app: &pergola::App<V>, theme: Semantic) -> usize {
        let mut count = 0;
        for (_, node) in app.tree().iter() {
            if let Node::Rect { rect, fill, .. } = node {
                // CTA buttons are >= 48x24; 16x16 checked Checkboxes are not CTAs.
                if *fill == theme.accent_fill() && rect.w() >= 48.0 && rect.h() >= 24.0 {
                    count += 1;
                }
            }
        }
        count
    }

    fn click_rect<V: pergola::View>(app: &mut pergola::App<V>, r: Rect) {
        let at = Point::new(r.x() + r.w() * 0.5, r.y() + r.h() * 0.5);
        app.handle_event(Event::PointerMove { at });
        app.handle_event(Event::PointerDown { at });
        app.handle_event(Event::PointerUp { at });
    }

    // ────────────────────────────────────────────────────────────────────────
    // 1. CLI & Mode 1 (--gpu-boot-decide) crash-rollback lifecycle
    // ────────────────────────────────────────────────────────────────────────

    #[test]
    fn cli_parses_all_three_modes_and_rejects_bad_flags() {
        assert_eq!(
            parse_args(["--gpu-boot-decide", "--state", "/tmp/s"]).unwrap(),
            Command::GpuBootDecide {
                state_path: PathBuf::from("/tmp/s"),
            }
        );
        assert_eq!(
            parse_args(["--gpu-trial", "--driver", "atrium_gpu_amd", "--demo"]).unwrap(),
            Command::GpuTrial {
                driver: Some("atrium_gpu_amd".into()),
                state_path: PathBuf::from(ostiarius::gpu_trial::DEFAULT_STATE_PATH),
                demo: true,
            }
        );
        assert_eq!(
            parse_args(["--first-boot", "--oobe-file", "/tmp/oobe.toml", "--demo"]).unwrap(),
            Command::FirstBoot {
                oobe_file: PathBuf::from("/tmp/oobe.toml"),
                demo: true,
            }
        );
        assert_eq!(parse_args(["--help"]).unwrap(), Command::Help);

        assert_eq!(parse_args::<[&str; 0], _>([]), Err(CliError::MissingMode));
        assert_eq!(
            parse_args(["--gpu-boot-decide", "--first-boot"]),
            Err(CliError::ConflictingModes)
        );
        assert!(matches!(
            parse_args(["--gpu-trial", "--driver", "../evil;rm"]),
            Err(CliError::InvalidDriver(_))
        ));
        assert_eq!(
            parse_args(["--gpu-boot-decide", "--demo"]),
            Err(CliError::FlagNotAllowedForMode("--demo"))
        );
    }

    #[test]
    fn gpu_boot_decide_full_crash_rollback_and_confirm_lifecycle() {
        let dir = temp_dir("boot-decide");
        let state_path = dir.join("gpu-trial.state");
        let latch = GpuTrialLatch::new(&state_path);

        // 1. Missing state fails closed to safe_graphics.
        let (dec, line) = run_gpu_boot_decide(&state_path);
        assert_eq!(dec, GpuBootDecision::UseSafeGraphics);
        assert_eq!(line, "ACTION=safe_graphics");

        // 2. Armed -> Pending (persisted durably BEFORE kldload).
        latch.arm_trial("atrium_gpu_amd").unwrap();
        let (dec, line) = run_gpu_boot_decide(&state_path);
        assert_eq!(
            dec,
            GpuBootDecision::LoadTrial {
                driver: "atrium_gpu_amd".into()
            }
        );
        assert_eq!(line, "ACTION=load_trial DRIVER=atrium_gpu_amd");
        assert_eq!(
            latch.read().unwrap(),
            GpuTrialState::Pending {
                driver: "atrium_gpu_amd".into()
            }
        );

        // 3. Simulated kernel panic / black-screen power-cycle while Pending:
        //    next boot observes Pending -> atomically reverts + fallback_safe.
        let (dec, line) = run_gpu_boot_decide(&state_path);
        assert_eq!(
            dec,
            GpuBootDecision::FallbackSafeGraphics {
                reverted_driver: "atrium_gpu_amd".into()
            }
        );
        assert_eq!(line, "ACTION=fallback_safe REVERTED=atrium_gpu_amd");
        assert_eq!(
            latch.read().unwrap(),
            GpuTrialState::Reverted {
                driver: "atrium_gpu_amd".into(),
                reason: PREVIOUS_TRIAL_UNCONFIRMED_REASON.into(),
            }
        );

        // 4. Subsequent boot stays safely on safe_graphics without looping.
        let (dec, line) = run_gpu_boot_decide(&state_path);
        assert_eq!(dec, GpuBootDecision::UseSafeGraphics);
        assert_eq!(line, "ACTION=safe_graphics");

        // 5. Re-arm -> Pending -> Confirm -> LoadConfirmed on subsequent boots.
        latch.arm_trial("atrium_virtio_gpu").unwrap();
        assert_eq!(
            run_gpu_boot_decide(&state_path).1,
            "ACTION=load_trial DRIVER=atrium_virtio_gpu"
        );
        latch.confirm_trial().unwrap();
        assert_eq!(
            run_gpu_boot_decide(&state_path).1,
            "ACTION=load_confirmed DRIVER=atrium_virtio_gpu"
        );

        // 6. Defensive formatting rejects injected driver names.
        assert_eq!(
            format_boot_decision(&GpuBootDecision::LoadTrial {
                driver: "bad;id".into()
            }),
            "ACTION=safe_graphics"
        );
        assert_eq!(
            format_boot_decision(&GpuBootDecision::FallbackSafeGraphics {
                reverted_driver: "bad\nline".into()
            }),
            "ACTION=safe_graphics"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gpu_trial_arm_cli_parses_rejects_invalid_and_rearms_reverted_latch() {
        assert!(USAGE.contains("--gpu-trial-arm"));

        // Default state path + explicit state path.
        assert_eq!(
            parse_args(["--gpu-trial-arm", "--driver", "atrium_gpu_amd"]).unwrap(),
            Command::GpuTrialArm {
                driver: "atrium_gpu_amd".into(),
                state_path: PathBuf::from(ostiarius::gpu_trial::DEFAULT_STATE_PATH),
            }
        );
        assert_eq!(
            parse_args([
                "--gpu-trial-arm",
                "--driver",
                "atrium_virtio_gpu",
                "--state",
                "/tmp/custom-gpu-trial.state",
            ])
            .unwrap(),
            Command::GpuTrialArm {
                driver: "atrium_virtio_gpu".into(),
                state_path: PathBuf::from("/tmp/custom-gpu-trial.state"),
            }
        );

        // Missing, "none", and invalid tokens rejected before touching any file.
        assert_eq!(
            parse_args(["--gpu-trial-arm"]),
            Err(CliError::MissingRequiredFlag("--driver"))
        );
        assert_eq!(
            parse_args(["--gpu-trial-arm", "--driver"]),
            Err(CliError::MissingValue("--driver"))
        );
        assert_eq!(
            parse_args(["--gpu-trial-arm", "--driver", "none"]),
            Err(CliError::InvalidDriver("none".into()))
        );
        assert_eq!(
            parse_args(["--gpu-trial-arm", "--driver", "../evil"]),
            Err(CliError::InvalidDriver("../evil".into()))
        );
        assert_eq!(
            parse_args(["--gpu-trial-arm", "--driver", "../evil;rm"]),
            Err(CliError::InvalidDriver("../evil;rm".into()))
        );
        assert_eq!(
            parse_args(["--gpu-trial-arm", "--driver", "Atrium_Gpu"]),
            Err(CliError::InvalidDriver("Atrium_Gpu".into()))
        );
        assert_eq!(
            parse_args(["--gpu-trial-arm", "--driver", "atrium_gpu_amd", "--demo"]),
            Err(CliError::FlagNotAllowedForMode("--demo"))
        );
        assert_eq!(
            parse_args(["--gpu-trial-arm", "--gpu-boot-decide"]),
            Err(CliError::ConflictingModes)
        );

        // Rejects invalid / "none" tokens in arm_gpu_trial without creating or modifying files.
        let dir = temp_dir("gpu-trial-arm");
        let untouched = dir.join("untouched.state");
        assert!(matches!(
            arm_gpu_trial(&untouched, "../evil"),
            Err(GpuTrialArmError::InvalidDriver(_))
        ));
        assert!(matches!(
            arm_gpu_trial(&untouched, "none"),
            Err(GpuTrialArmError::InvalidDriver(_))
        ));
        assert!(matches!(
            arm_gpu_trial(&untouched, ""),
            Err(GpuTrialArmError::InvalidDriver(_))
        ));
        assert!(!untouched.exists(), "rejected driver must never touch disk");

        // Reverted -> Armed transition on a tempdir latch file (0600 atomic write).
        let state_path = dir.join("gpu-trial.state");
        let latch = GpuTrialLatch::new(&state_path);
        latch.arm_trial("atrium_gpu_amd").unwrap();
        assert_eq!(
            run_gpu_boot_decide(&state_path).0,
            GpuBootDecision::LoadTrial {
                driver: "atrium_gpu_amd".into()
            }
        );
        latch.revert_trial("user reverted / timed out").unwrap();
        assert!(matches!(
            latch.read().unwrap(),
            GpuTrialState::Reverted { .. }
        ));

        let out = arm_gpu_trial(&state_path, "atrium_gpu_amd").unwrap();
        assert_eq!(out, "gpu_trial=armed driver=atrium_gpu_amd");
        assert_eq!(
            latch.read().unwrap(),
            GpuTrialState::Armed {
                driver: "atrium_gpu_amd".into()
            }
        );
        let mode = std::fs::metadata(&state_path).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(
            run_gpu_boot_decide(&state_path).1,
            "ACTION=load_trial DRIVER=atrium_gpu_amd"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ────────────────────────────────────────────────────────────────────────
    // 2. Mode 2 (--gpu-trial) 15 s trusted sheet headless Pergola UI tests
    // ────────────────────────────────────────────────────────────────────────

    #[test]
    fn gpu_trial_sheet_budgets_chrome_and_countdown_timeout_revert() {
        let dir = temp_dir("trial-timeout");
        let state_path = dir.join("gpu-trial.state");
        let latch = GpuTrialLatch::new(&state_path);
        latch.arm_trial("atrium_gpu_amd").unwrap();
        assert_eq!(
            run_gpu_boot_decide(&state_path).1,
            "ACTION=load_trial DRIVER=atrium_gpu_amd"
        );

        let backend = Arc::new(LatchGpuTrialBackend::new(state_path.clone()));
        let (mut app, ctrl) = build_gpu_trial_app("atrium_gpu_amd", backend);

        let deltas = app.tick();
        assert!(!deltas.is_empty(), "initial render must emit deltas");
        // Dirty flag wiring: steady state emits zero deltas.
        assert!(app.tick().is_empty(), "idle tick must emit zero deltas");

        // Chrome & budget checks.
        assert!(
            app.tree().len() < 600,
            "GPU trial sheet exceeded 600 ops: {}",
            app.tree().len()
        );
        let pages = count_atlas_pages(&app);
        assert!(
            pages.len() <= 7,
            "GPU trial sheet exceeded 7 atlas pages: {pages:?}"
        );
        assert_eq!(
            count_accent_cta_rects(&app, Semantic::LIGHT),
            1,
            "GPU trial sheet must have exactly 1 accent_fill CTA"
        );

        // Verify AppMark(MONITOR), prompt text, and 15s countdown label are present.
        let mut saw_monitor = false;
        let mut saw_prompt = false;
        let mut saw_15s = false;
        let monitor_str = phosphor::MONITOR.to_string();
        for (_, node) in app.tree().iter() {
            if let Node::Text { content, style, .. } = node {
                if content == &monitor_str && style.family == font::ICONS {
                    saw_monitor = true;
                }
                if content == "Keep Accelerated Graphics (atrium_gpu_amd)?" {
                    saw_prompt = true;
                }
                if content == "Reverting to Safe Graphics in 15s…" {
                    saw_15s = true;
                }
            }
        }
        assert!(saw_monitor, "missing AppMark(MONITOR) glyph");
        assert!(saw_prompt, "missing driver confirmation prompt");
        assert!(saw_15s, "missing initial 15s countdown text");

        // Advance countdown to 10s remaining -> dirty flag triggers redraw.
        ctrl.advance_countdown(5_000);
        let deltas = app.tick();
        assert!(!deltas.is_empty(), "countdown tick must mark view dirty");
        assert!(app.tree().iter().any(|(_, n)| matches!(
            n,
            Node::Text { content, .. } if content == "Reverting to Safe Graphics in 10s…"
        )));

        // Advance countdown to 0s -> automatic revert + exit code 2 + durable Reverted state.
        ctrl.advance_countdown(15_000);
        assert_eq!(ctrl.outcome.get(), Some(GpuTrialOutcome::Reverted));
        assert_eq!(ctrl.outcome.get().unwrap().exit_code(), EXIT_REVERTED);
        assert!(matches!(
            latch.read().unwrap(),
            GpuTrialState::Reverted { ref driver, .. } if driver == "atrium_gpu_amd"
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gpu_trial_sheet_esc_revert_and_keep_confirm_clicks() {
        // Test A: Esc immediately reverts (exit code 2).
        let demo_esc = Arc::new(DemoGpuTrialBackend::new());
        let (mut app, ctrl) = build_gpu_trial_app("atrium_gpu_amd", demo_esc.clone());
        let _ = app.tick();

        let handled = ctrl.handle_key_event(&Event::Key {
            key: Key::Escape,
            kind: KeyEventKind::Down,
            modifiers: Modifiers::default(),
            chars: String::new(),
        });
        assert!(handled, "Esc must be handled by GPU trial controller");
        assert_eq!(ctrl.outcome.get(), Some(GpuTrialOutcome::Reverted));
        assert_eq!(ctrl.outcome.get().unwrap().exit_code(), EXIT_REVERTED);
        assert!(demo_esc
            .actions()
            .iter()
            .any(|a| a.starts_with("revert:")));

        // Test B: Clicking "Keep Accelerated Graphics" confirms trial on real latch (exit code 0).
        let dir = temp_dir("trial-confirm");
        let state_path = dir.join("gpu-trial.state");
        let latch = GpuTrialLatch::new(&state_path);
        latch.arm_trial("atrium_gpu_amd").unwrap();
        let _ = run_gpu_boot_decide(&state_path);

        let backend = Arc::new(LatchGpuTrialBackend::new(state_path.clone()));
        let (mut app, ctrl) = build_gpu_trial_app("atrium_gpu_amd", backend);
        let _ = app.tick();

        let (_, btns) = sheet_layout(SHEET_W as f32, SHEET_H as f32);
        click_rect(&mut app, btns.keep);

        assert_eq!(ctrl.outcome.get(), Some(GpuTrialOutcome::Confirmed));
        assert_eq!(ctrl.outcome.get().unwrap().exit_code(), EXIT_CONFIRMED);
        assert_eq!(
            latch.read().unwrap(),
            GpuTrialState::Confirmed {
                driver: "atrium_gpu_amd".into()
            }
        );

        // Test C: Clicking "Revert to Safe Graphics" reverts cleanly (exit code 2).
        let demo_rev = Arc::new(DemoGpuTrialBackend::new());
        let (mut app, ctrl) = build_gpu_trial_app("atrium_virtio_gpu", demo_rev.clone());
        let _ = app.tick();
        click_rect(&mut app, btns.revert);
        assert_eq!(ctrl.outcome.get(), Some(GpuTrialOutcome::Reverted));
        assert_eq!(ctrl.outcome.get().unwrap().exit_code(), EXIT_REVERTED);
        assert!(demo_rev
            .actions()
            .iter()
            .any(|a| a.starts_with("revert:")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ────────────────────────────────────────────────────────────────────────
    // 3. Mode 3 (--first-boot) OOBE config, passcode, RecoveryKeyCard & HKDF
    // ────────────────────────────────────────────────────────────────────────

    #[test]
    fn oobe_pending_parser_accepts_conditord_schema_and_rejects_hostile_input() {
        let valid = b"\
schema = 1
username = \"alice\"
full_name = \"Alice Rivera\"
hostname = \"atrium-box\"
timezone = \"America/Los_Angeles\"
keymap = \"us\"
use_24h_clock = true
enable_scratch_workspace = true
gpu_trial_armed = true
tpm_tier_detected = \"N\"

[work_persona]
name = \"work\"
color_token = \"amber\"
cross_persona_crossing = false
";
        let cfg = parse_oobe_pending(valid).unwrap();
        assert_eq!(cfg.username, "alice");
        assert_eq!(cfg.full_name, "Alice Rivera");
        assert_eq!(cfg.tpm_tier, TpmTier::N);
        assert!(cfg.enable_scratch_workspace);
        assert!(cfg.gpu_trial_armed);
        let wp = cfg.work_persona.unwrap();
        assert_eq!(wp.name, "work");
        assert_eq!(wp.color_token, "amber");
        assert!(!wp.cross_persona_crossing);

        // Hostile / malformed inputs rejected.
        assert!(matches!(
            parse_oobe_pending(&vec![b'a'; 9000]),
            Err(OobeConfigError::Oversized)
        ));
        assert!(parse_oobe_pending(b"schema = 2\nusername = \"alice\"\n").is_err());
        assert!(parse_oobe_pending(b"schema = 1\nusername = \"ROOT\"\n").is_err());
        assert!(parse_oobe_pending(b"schema = 1\nusername = \"alice\"\nevil = \"1\"\n").is_err());

        // Symlink rejected by read_oobe_pending and remove_oobe_pending.
        let dir = temp_dir("oobe-symlink");
        let target = dir.join("real.toml");
        std::fs::write(&target, valid).unwrap();
        let link = dir.join("oobe-pending.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(read_oobe_pending(&link).is_err());
        assert!(remove_oobe_pending(&link).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_boot_passcode_validation_and_recovery_hkdf_parity() {
        assert!(!validate_passcode("", "").is_valid);
        assert_eq!(
            validate_passcode("short", "short").strength,
            PasscodeStrength::TooShort
        );
        assert!(!validate_passcode("short", "short").is_valid);
        assert!(!validate_passcode("correct-horse", "mismatch").is_valid);
        assert!(!validate_passcode("bad\0passcode", "bad\0passcode").is_valid);
        let ok = validate_passcode("Atrium-Vault-2026!", "Atrium-Vault-2026!");
        assert!(ok.is_valid);
        assert_eq!(ok.strength, PasscodeStrength::Strong);

        // Verify ostiarius::recovery 16 B -> 32 B HKDF-SHA256 derivation parity.
        let secret = RecoverySecret::generate().unwrap();
        let code = secret.encode_code();
        let decoded = decode_recovery_code(code.as_str()).unwrap();
        assert_eq!(secret.as_bytes(), decoded.as_bytes());

        let key_direct = derive_recovery_key(secret.as_bytes());
        let key_from_code = derive_recovery_key_from_code(code.as_str()).unwrap();
        assert_eq!(key_direct.as_bytes(), key_from_code.as_bytes());

        let mut manual_okm = [0u8; 32];
        hkdf_sha256(b"", secret.as_bytes(), RECOVERY_KEY_HKDF_INFO, &mut manual_okm).unwrap();
        assert_eq!(key_from_code.as_bytes(), &manual_okm);
    }

    #[test]
    fn first_boot_oobe_end_to_end_gate_budgets_dirty_and_seal() {
        let dir = temp_dir("first-boot-e2e");
        let oobe_path = dir.join("oobe-pending.toml");
        std::fs::write(
            &oobe_path,
            "schema = 1\nusername = \"alice\"\nfull_name = \"Alice\"\ntpm_tier_detected = \"N\"\n",
        )
        .unwrap();
        let cfg = read_oobe_pending(&oobe_path).unwrap();
        assert_eq!(cfg.tpm_tier, TpmTier::N);

        let backend = Arc::new(DemoEnrollmentBackend::new());
        let save_dir = dir.join("usb-save");
        std::fs::create_dir_all(&save_dir).unwrap();
        let hooks = Arc::new(DefaultRecoveryHooks::with_save_dir(save_dir.clone()));

        let (mut app, ctrl) = build_first_boot_app(
            cfg,
            Some(oobe_path.clone()),
            backend.clone(),
            hooks,
        )
        .unwrap();

        // Passcode fields must be secret.
        assert!(ctrl.passcode.get_cloned().is_secret());
        assert!(ctrl.confirm_passcode.get_cloned().is_secret());

        // Initial paint (frame 1 renders + autofocuses Passcode field; frame 2 paints focus ring).
        let deltas = app.tick();
        assert!(!deltas.is_empty());
        let _ = app.tick();
        assert!(app.tick().is_empty(), "idle Step A tick must emit zero deltas");

        // Verify Step A trusted surface, Tier N warning, budgets.
        let t = Semantic::LIGHT;
        assert!(app.tree().len() < 600, "Step A ops >= 600: {}", app.tree().len());
        let step_a_pages = count_atlas_pages(&app);
        assert!(
            step_a_pages.len() <= 7,
            "Step A atlas pages > 7: {step_a_pages:?}"
        );
        assert!(
            count_accent_cta_rects(&app, t) <= 1,
            "Step A must have <= 1 accent_fill CTA"
        );

        let mut saw_bg_window = false;
        let mut saw_lock_key_mark = false;
        let mut saw_tier_n_warning = false;
        let mut saw_tier_n_footer = false;
        let mut saw_pcr_footer = false;
        let lock_key_str = phosphor::LOCK_KEY.to_string();
        for (_, node) in app.tree().iter() {
            match node {
                Node::Rect { rect, fill, .. }
                    if *fill == t.bg_window() && rect.w() >= 1200.0 && rect.h() >= 700.0 =>
                {
                    saw_bg_window = true;
                }
                Node::Text { content, style, .. } => {
                    if content == &lock_key_str && style.family == font::ICONS {
                        saw_lock_key_mark = true;
                    }
                    if content.contains("TPM Tier N") && style.color == t.warning_fg() {
                        saw_tier_n_warning = true;
                    }
                    if content.contains("passcode + recovery key") {
                        saw_tier_n_footer = true;
                    }
                    if content.contains("sealed to target PCRs") {
                        saw_pcr_footer = true;
                    }
                }
                _ => {}
            }
        }
        assert!(saw_bg_window, "missing fullscreen bg_window() trusted surface");
        assert!(saw_lock_key_mark, "missing AppMark(LOCK_KEY) glyph");
        assert!(saw_tier_n_warning, "Tier N must display warning_fg badge");
        assert!(
            saw_tier_n_footer,
            "Tier N footer must describe passcode + recovery key vaults"
        );
        assert!(
            !saw_pcr_footer,
            "Tier N must not claim vaults are sealed to target PCRs"
        );

        // Cannot advance to Step B while passcode is empty or mismatched.
        ctrl.advance_to_recovery();
        assert_eq!(ctrl.step.get(), OobeStep::Passcode);

        // Enter valid matching secret passcodes -> dirty flag updates -> advance to Step B.
        ctrl.passcode
            .set(TextEdit::new("Atrium-Vault-2026!").secret(true));
        ctrl.confirm_passcode
            .set(TextEdit::new("Atrium-Vault-2026!").secret(true));
        assert!(
            !app.tick().is_empty(),
            "typing passcode must mark view dirty"
        );
        assert_eq!(
            count_accent_cta_rects(&app, t),
            1,
            "Step A with valid passcode must enable 1 accent_fill CTA"
        );

        let layout = first_boot_layout(1280.0, 720.0);
        click_rect(&mut app, layout.step_a_continue);
        assert_eq!(ctrl.step.get(), OobeStep::RecoveryKey);

        // Render Step B (RecoveryKeyCard).
        let deltas = app.tick();
        assert!(!deltas.is_empty(), "transition to Step B must mark view dirty");
        assert!(app.tick().is_empty(), "idle Step B tick must emit zero deltas");

        // Check Step B budgets (ops < 600, atlas pages <= 7, MONO 13 pt present, SEAL_CHECK valid).
        assert!(app.tree().len() < 600, "Step B ops >= 600: {}", app.tree().len());
        let step_b_pages = count_atlas_pages(&app);
        assert!(
            step_b_pages.len() <= 7,
            "Step B atlas pages > 7: {step_b_pages:?}"
        );
        assert!(
            step_b_pages.contains(&(font::MONO.to_string(), (type_size::SM * 10.0) as u32)),
            "Step B must render recovery code in MONO 13 pt: {step_b_pages:?}"
        );

        let seal_str = phosphor::SEAL_CHECK.to_string();
        assert!(app.tree().iter().any(|(_, n)| matches!(
            n,
            Node::Text { content, style, .. }
                if content == &seal_str && style.family == font::ICONS && style.color == t.success_fg()
        )));

        // Reveal/mask toggle triggers dirty flag.
        assert!(!ctrl.card_state.is_revealed());
        ctrl.card_state.toggle_revealed();
        assert!(ctrl.card_state.is_revealed());
        assert!(!app.tick().is_empty(), "reveal toggle must mark view dirty");

        // Copy / Save to file (mode 0600) / Print hooks work.
        ctrl.trigger_copy();
        assert!(ctrl.action_feedback.get_cloned().contains("clipboard"));
        ctrl.trigger_save();
        assert!(ctrl.action_feedback.get_cloned().contains("0600"));
        let saved_files: Vec<_> = std::fs::read_dir(&save_dir)
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert_eq!(saved_files.len(), 1);
        let saved_mode = saved_files[0].metadata().unwrap().mode() & 0o777;
        assert_eq!(saved_mode, 0o600, "saved recovery file must be mode 0600");
        ctrl.trigger_print();
        assert!(ctrl.action_feedback.get_cloned().contains("Write the key down"));

        // MANDATORY CONFIRMATION GATE: before checkbox is checked, clicking Finish MUST NOT seal!
        assert!(!ctrl.is_recovery_confirmed());
        assert_eq!(
            count_accent_cta_rects(&app, t),
            0,
            "Finish CTA must be disabled (0 accent_fill CTAs) before confirmation"
        );
        click_rect(&mut app, layout.step_b_finish);
        assert!(!ctrl.completed.get(), "Finish must be blocked until confirmed");
        assert!(backend.record().is_none(), "vault must not seal before confirmation");
        assert!(oobe_path.exists(), "oobe-pending.toml must stay until sealed");

        // Check confirmation box -> dirty flag updates -> Finish CTA unlocks (1 accent_fill CTA).
        ctrl.card_state.acknowledged.set(Check::On);
        assert!(ctrl.is_recovery_confirmed());
        assert!(
            !app.tick().is_empty(),
            "checking confirmation box must mark view dirty"
        );
        assert_eq!(
            count_accent_cta_rects(&app, t),
            1,
            "confirmed Step B must have exactly 1 accent_fill CTA"
        );

        // Also check 1024x768 layout budget + AppMark clearance.
        ctrl.viewport_w.set(1024.0);
        ctrl.viewport_h.set(768.0);
        let _ = app.tick();
        assert!(app.tree().len() < 600);
        assert!(count_atlas_pages(&app).len() <= 7);
        let layout_1024 = first_boot_layout(1024.0, 768.0);
        assert!(layout_1024.card.y() >= APP_MARK_SIZE + 16.0);

        // Click "Finish & Seal Vault" -> seals vault, scrubs passcode, removes oobe-pending.toml,
        // hands off to vestibulum.
        click_rect(&mut app, layout_1024.step_b_finish);
        assert!(ctrl.completed.get(), "Finish & Seal Vault must complete OOBE");
        let rec = backend.record().expect("seal_vault must be called");
        assert_eq!(rec.username, "alice");
        assert_eq!(rec.passcode_len, "Atrium-Vault-2026!".len());
        assert!(rec.recovery_code_valid);
        assert_eq!(rec.derived_key_len, 32);
        assert!(rec.handoff_called, "vestibulum handoff must be invoked");
        assert!(
            !oobe_path.exists(),
            "oobe-pending.toml must be removed after sealing"
        );
        assert!(
            ctrl.passcode.get_cloned().text().is_empty(),
            "passcode buffer must be scrubbed after sealing"
        );
        assert!(
            ctrl.confirm_passcode.get_cloned().text().is_empty(),
            "confirm passcode buffer must be scrubbed after sealing"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_boot_oobe_footer_reflects_tpm_tier_honestly() {
        let dir = temp_dir("first-boot-footer-tiers");
        let t = Semantic::LIGHT;

        for (tier_str, expected_tier, expect_pcr) in [
            ("T", TpmTier::T, true),
            ("M", TpmTier::M, true),
            ("N", TpmTier::N, false),
        ] {
            let oobe_toml = format!(
                "schema = 1\nusername = \"alice\"\nfull_name = \"Alice\"\ntpm_tier_detected = \"{tier_str}\"\n"
            );
            let cfg = parse_oobe_pending(oobe_toml.as_bytes()).unwrap();
            assert_eq!(cfg.tpm_tier, expected_tier);

            let backend = Arc::new(DemoEnrollmentBackend::new());
            let hooks = Arc::new(DefaultRecoveryHooks::with_save_dir(dir.clone()));
            let (mut app, _ctrl) = build_first_boot_app(cfg, None, backend, hooks).unwrap();
            let _ = app.tick();

            let mut saw_pcr_footer = false;
            let mut saw_tier_n_footer = false;
            let mut saw_tier_n_warning = false;
            for (_, node) in app.tree().iter() {
                if let Node::Text { content, style, .. } = node {
                    if content.contains("sealed to target PCRs") {
                        saw_pcr_footer = true;
                    }
                    if content.contains("passcode + recovery key") {
                        saw_tier_n_footer = true;
                    }
                    if content.contains("TPM Tier N") && style.color == t.warning_fg() {
                        saw_tier_n_warning = true;
                    }
                }
            }

            assert_eq!(
                saw_pcr_footer, expect_pcr,
                "Tier {tier_str} PCR footer mismatch"
            );
            assert_eq!(
                saw_tier_n_footer, !expect_pcr,
                "Tier {tier_str} passcode + recovery key footer mismatch"
            );
            assert_eq!(
                saw_tier_n_warning,
                expected_tier == TpmTier::N,
                "Tier {tier_str} warning badge mismatch"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ────────────────────────────────────────────────────────────────────────
    // 4. Companion FreeBSD rc.d script (`etc/rc.d/atrium-gpu-trial`) tests
    // ────────────────────────────────────────────────────────────────────────

    #[test]
    fn rc_d_script_validates_tokens_loads_driver_and_marks_bootfb_on_fallback() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        let script_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("etc")
            .join("rc.d")
            .join("atrium-gpu-trial");
        assert!(script_path.is_file(), "rc.d script must exist");

        // 1. POSIX syntax check.
        let syn = Command::new("sh")
            .arg("-n")
            .arg(&script_path)
            .output()
            .expect("sh -n");
        assert!(
            syn.status.success(),
            "sh -n failed: {}",
            String::from_utf8_lossy(&syn.stderr)
        );

        // 2. Verify required FreeBSD rcorder headers and zero eval / loader.conf mutation.
        let script_src = std::fs::read_to_string(&script_path).unwrap();
        assert!(script_src.contains("# PROVIDE: atrium_gpu_trial"));
        assert!(script_src.contains("# REQUIRE: FILESYSTEMS"));
        assert!(script_src.contains("# BEFORE: frescod"));
        assert!(
            !script_src.lines().any(|l| {
                let t = l.trim();
                !t.starts_with('#') && t.contains("eval ")
            }),
            "rc.d script must never use eval"
        );

        // 3. Exercise the script's functions under a stubbed rc.subr & kldload.
        let dir = temp_dir("rc-script");
        let stub_rc_subr = dir.join("rc.subr");
        std::fs::write(
            &stub_rc_subr,
            "load_rc_config() { :; }\nrun_rc_command() { eval \"$start_cmd\"; }\n",
        )
        .unwrap();

        let patched = script_src.replace(
            ". /etc/rc.subr",
            &format!(". \"{}\"", stub_rc_subr.display()),
        );
        let test_script = dir.join("atrium-gpu-trial.test.sh");
        std::fs::write(&test_script, patched).unwrap();

        let kld_log = dir.join("kldload.log");
        let marker = dir.join("scanout.env");
        let bin_dir = dir.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();

        let fake_kldload = bin_dir.join("kldload");
        std::fs::write(
            &fake_kldload,
            format!(
                "#!/bin/sh\necho \"$*\" >> \"{}\"\n[ \"$FAKE_KLDLOAD_FAIL\" = 1 ] && exit 1\nexit 0\n",
                kld_log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_kldload, std::fs::Permissions::from_mode(0o755)).unwrap();

        let fake_oobe = bin_dir.join("atrium-oobe");
        std::fs::write(&fake_oobe, "#!/bin/sh\nprintf '%s\\n' \"$FAKE_DECISION\"\n").unwrap();
        std::fs::set_permissions(&fake_oobe, std::fs::Permissions::from_mode(0o755)).unwrap();

        let path_env = format!(
            "{}:{}",
            bin_dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );

        let run_case = |decision: &str, kld_fail: bool| {
            let _ = std::fs::remove_file(&kld_log);
            let _ = std::fs::remove_file(&marker);
            Command::new("sh")
                .arg(&test_script)
                .arg("start")
                .env("PATH", &path_env)
                .env("atrium_gpu_trial_enable", "YES")
                .env("atrium_gpu_trial_bin", &fake_oobe)
                .env("atrium_gpu_trial_marker", &marker)
                .env("FAKE_DECISION", decision)
                .env("FAKE_KLDLOAD_FAIL", if kld_fail { "1" } else { "0" })
                .output()
                .expect("run rc.d test script")
        };

        // Case A: load_trial with valid driver -> invokes kldload -n -- atrium_gpu_amd, no bootfb marker.
        let out = run_case("ACTION=load_trial DRIVER=atrium_gpu_amd", false);
        assert!(out.status.success());
        assert_eq!(
            std::fs::read_to_string(&kld_log).unwrap().trim(),
            "-n -- atrium_gpu_amd"
        );
        assert!(!marker.exists(), "successful kldload must not leave bootfb marker");

        // Case B: kldload failure -> writes FRESCOD_SCANOUT=bootfb marker.
        let out = run_case("ACTION=load_trial DRIVER=atrium_gpu_amd", true);
        assert!(out.status.success());
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap().trim(),
            "FRESCOD_SCANOUT=bootfb"
        );

        // Case C: fallback_safe -> skips kldload, writes FRESCOD_SCANOUT=bootfb marker.
        let out = run_case("ACTION=fallback_safe REVERTED=atrium_gpu_amd", false);
        assert!(out.status.success());
        assert!(!kld_log.exists(), "fallback_safe must not call kldload");
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap().trim(),
            "FRESCOD_SCANOUT=bootfb"
        );

        // Case D: hostile injection token -> refused, skips kldload, writes FRESCOD_SCANOUT=bootfb.
        let out = run_case("ACTION=load_trial DRIVER=atrium_gpu_amd;touch_pwn", false);
        assert!(out.status.success());
        assert!(!kld_log.exists(), "invalid driver token must never reach kldload");
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap().trim(),
            "FRESCOD_SCANOUT=bootfb"
        );

        // Case E: uppercase driver token rejected regardless of locale.
        let out = run_case("ACTION=load_confirmed DRIVER=Atrium_Gpu", false);
        assert!(out.status.success());
        assert!(!kld_log.exists(), "uppercase driver token must be rejected");
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap().trim(),
            "FRESCOD_SCANOUT=bootfb"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ────────────────────────────────────────────────────────────────────────
    // 5. Headless First-Boot Sealing (--first-boot-cli) & Recovery (--recover-cli)
    // ────────────────────────────────────────────────────────────────────────

    #[test]
    fn cli_parses_headless_first_boot_and_recover_modes_and_rejects_bad_flags() {
        assert!(USAGE.contains("--first-boot-cli"));
        assert!(USAGE.contains("--recover-cli"));

        assert_eq!(
            parse_args([
                "--first-boot-cli",
                "--oobe-file",
                "/var/db/atrium/oobe-pending.toml",
                "--passcode-file",
                "/tmp/pass",
                "--recovery-out",
                "/tmp/rec",
            ])
            .unwrap(),
            Command::FirstBootCli {
                oobe_file: PathBuf::from("/var/db/atrium/oobe-pending.toml"),
                passcode_file: PathBuf::from("/tmp/pass"),
                recovery_out: Some(PathBuf::from("/tmp/rec")),
                recovery_in: None,
                demo: false,
            }
        );

        assert_eq!(
            parse_args([
                "--first-boot-cli",
                "--oobe-file",
                "/tmp/oobe.toml",
                "--passcode-file",
                "/tmp/pass",
                "--demo",
            ])
            .unwrap(),
            Command::FirstBootCli {
                oobe_file: PathBuf::from("/tmp/oobe.toml"),
                passcode_file: PathBuf::from("/tmp/pass"),
                recovery_out: None,
                recovery_in: None,
                demo: true,
            }
        );

        assert_eq!(
            parse_args([
                "--recover-cli",
                "--user",
                "alice",
                "--recovery-file",
                "/tmp/rec",
                "--new-passcode-file",
                "/tmp/newpass",
            ])
            .unwrap(),
            Command::RecoverCli {
                user: "alice".into(),
                recovery_file: PathBuf::from("/tmp/rec"),
                new_passcode_file: PathBuf::from("/tmp/newpass"),
                demo: false,
            }
        );

        // Missing required flags rejected.
        assert_eq!(
            parse_args(["--first-boot-cli", "--passcode-file", "/tmp/p"]),
            Err(CliError::MissingRequiredFlag("--oobe-file"))
        );
        assert_eq!(
            parse_args(["--first-boot-cli", "--oobe-file", "/tmp/o"]),
            Err(CliError::MissingRequiredFlag("--passcode-file"))
        );
        assert_eq!(
            parse_args([
                "--recover-cli",
                "--recovery-file",
                "/tmp/r",
                "--new-passcode-file",
                "/tmp/p"
            ]),
            Err(CliError::MissingRequiredFlag("--user"))
        );
        assert_eq!(
            parse_args([
                "--recover-cli",
                "--user",
                "alice",
                "--new-passcode-file",
                "/tmp/p"
            ]),
            Err(CliError::MissingRequiredFlag("--recovery-file"))
        );
        assert_eq!(
            parse_args([
                "--recover-cli",
                "--user",
                "alice",
                "--recovery-file",
                "/tmp/r"
            ]),
            Err(CliError::MissingRequiredFlag("--new-passcode-file"))
        );

        // Conflicting modes rejected.
        assert_eq!(
            parse_args(["--first-boot-cli", "--recover-cli"]),
            Err(CliError::ConflictingModes)
        );
        assert_eq!(
            parse_args(["--first-boot", "--first-boot-cli"]),
            Err(CliError::ConflictingModes)
        );

        // Cross-mode flags rejected.
        assert_eq!(
            parse_args([
                "--first-boot-cli",
                "--oobe-file",
                "/tmp/o",
                "--passcode-file",
                "/tmp/p",
                "--user",
                "alice"
            ]),
            Err(CliError::FlagNotAllowedForMode("--user"))
        );
        assert_eq!(
            parse_args([
                "--recover-cli",
                "--user",
                "alice",
                "--recovery-file",
                "/tmp/r",
                "--new-passcode-file",
                "/tmp/p",
                "--recovery-out",
                "/tmp/out"
            ]),
            Err(CliError::FlagNotAllowedForMode("--recovery-out"))
        );
        assert_eq!(
            parse_args(["--first-boot", "--passcode-file", "/tmp/p"]),
            Err(CliError::FlagNotAllowedForMode("--passcode-file"))
        );

        // Invalid username tokens & inline passcodes rejected.
        assert!(matches!(
            parse_args([
                "--recover-cli",
                "--user",
                "ROOT",
                "--recovery-file",
                "/tmp/r",
                "--new-passcode-file",
                "/tmp/p"
            ]),
            Err(CliError::InvalidUser(_))
        ));
        assert!(matches!(
            parse_args([
                "--recover-cli",
                "--user",
                "../evil",
                "--recovery-file",
                "/tmp/r",
                "--new-passcode-file",
                "/tmp/p"
            ]),
            Err(CliError::InvalidUser(_))
        ));
        assert!(matches!(
            parse_args(["--first-boot-cli", "--passcode", "secret-on-argv"]),
            Err(CliError::UnknownFlag(_))
        ));
    }

    #[test]
    fn read_secret_file_enforces_nofollow_regular_mode_bounds_and_newline_trim() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("secret-file");

        // 1. Valid 0600 file with CRLF trims at most one trailing \r\n.
        let p_ok = dir.join("pass.txt");
        std::fs::write(&p_ok, b"Atrium-Pass-2026!\r\n").unwrap();
        std::fs::set_permissions(&p_ok, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            read_secret_file(&p_ok, MAX_PASSCODE_LEN, true).unwrap(),
            "Atrium-Pass-2026!"
        );

        // 2. Stricter 0400 mode is allowed.
        let p_ro = dir.join("pass-ro.txt");
        std::fs::write(&p_ro, b"Atrium-Pass-2026!\n").unwrap();
        std::fs::set_permissions(&p_ro, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert_eq!(
            read_secret_file(&p_ro, MAX_PASSCODE_LEN, true).unwrap(),
            "Atrium-Pass-2026!"
        );

        // 3. Double newline trims only ONE trailing newline.
        let p_double_nl = dir.join("pass-2nl.txt");
        std::fs::write(&p_double_nl, b"Atrium-Pass-2026!\n\n").unwrap();
        std::fs::set_permissions(&p_double_nl, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            read_secret_file(&p_double_nl, MAX_PASSCODE_LEN, true).unwrap(),
            "Atrium-Pass-2026!\n"
        );

        // 4. World-readable 0644 and group-readable 0640 refused when require_private_mode=true.
        let p_world = dir.join("pass-0644.txt");
        std::fs::write(&p_world, b"Atrium-Pass-2026!\n").unwrap();
        std::fs::set_permissions(&p_world, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_secret_file(&p_world, MAX_PASSCODE_LEN, true).is_err());
        // Allowed when require_private_mode=false (e.g. recovery code file).
        assert_eq!(
            read_secret_file(&p_world, MAX_RECOVERY_FILE_BYTES, false).unwrap(),
            "Atrium-Pass-2026!"
        );

        let p_group = dir.join("pass-0640.txt");
        std::fs::write(&p_group, b"Atrium-Pass-2026!\n").unwrap();
        std::fs::set_permissions(&p_group, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(read_secret_file(&p_group, MAX_PASSCODE_LEN, true).is_err());

        // 5. Symlink refused regardless of require_private_mode (O_NOFOLLOW).
        let link = dir.join("pass-link.txt");
        std::os::unix::fs::symlink(&p_ok, &link).unwrap();
        assert!(read_secret_file(&link, MAX_PASSCODE_LEN, true).is_err());
        assert!(read_secret_file(&link, MAX_RECOVERY_FILE_BYTES, false).is_err());

        // 6. Directory refused (not S_IFREG).
        assert!(read_secret_file(&dir, MAX_PASSCODE_LEN, false).is_err());

        // 7. Oversized file refused.
        let p_big = dir.join("pass-big.txt");
        std::fs::write(&p_big, vec![b'A'; MAX_PASSCODE_LEN + 1]).unwrap();
        std::fs::set_permissions(&p_big, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_secret_file(&p_big, MAX_PASSCODE_LEN, true).is_err());

        // 8. Non-UTF-8 refused.
        let p_bin = dir.join("pass-bin.txt");
        std::fs::write(&p_bin, [0xffu8, 0xfe, 0xfd]).unwrap();
        std::fs::set_permissions(&p_bin, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_secret_file(&p_bin, MAX_PASSCODE_LEN, true).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_restore_seals_with_the_old_recovery_key_and_shows_no_new_one() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("restore-seal");
        let oobe_path = dir.join("oobe-pending.toml");
        std::fs::write(&oobe_path, "schema = 1\nusername = \"alice\"\nfull_name = \"Alice\"\ntpm_tier_detected = \"M\"\n").unwrap();
        let pass = dir.join("pass.txt");
        std::fs::write(&pass, "correct horse battery").unwrap();
        std::fs::set_permissions(&pass, std::fs::Permissions::from_mode(0o600)).unwrap();
        let old = ostiarius::recovery::RecoverySecret::generate().unwrap().encode_code().as_str().to_string();
        let rec = dir.join("rec.txt");
        std::fs::write(&rec, format!("{old}\n")).unwrap();
        std::fs::set_permissions(&rec, std::fs::Permissions::from_mode(0o600)).unwrap();
        let backend = DemoEnrollmentBackend::new();
        let out = dir.join("out.txt");
        assert!(crate::first_boot::run_first_boot_cli_with(&oobe_path, &pass, Some(&out), Some(&rec), &backend).is_err());
        assert!(backend.record().is_none());
        crate::first_boot::run_first_boot_cli_with(&oobe_path, &pass, None, Some(&rec), &backend).unwrap();
        assert!(!oobe_path.exists());
        assert!(!out.exists());
        // The store answers the old card: it was sealed with that key.
        let newpass = dir.join("new.txt");
        std::fs::write(&newpass, "another horse battery").unwrap();
        std::fs::set_permissions(&newpass, std::fs::Permissions::from_mode(0o600)).unwrap();
        run_recover_cli("alice", &rec, &newpass, &backend).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_flags_parse_strictly() {
        assert_eq!(
            parse_args(["--restore-begin", "--disk", "/dev/da1", "--recovery-file", "/tmp/r", "--oobe-file", "/tmp/o"]).unwrap(),
            Command::RestoreBegin { disk: PathBuf::from("/dev/da1"), recovery_file: PathBuf::from("/tmp/r"), oobe_file: PathBuf::from("/tmp/o") }
        );
        assert_eq!(parse_args(["--restore-end"]).unwrap(), Command::RestoreEnd);
        assert!(parse_args(["--restore-begin", "--recovery-file", "/tmp/r"]).is_err(), "no disk");
        assert!(parse_args(["--restore-begin", "--disk", "/dev/da1"]).is_err(), "no key");
        assert!(parse_args(["--restore-end", "--disk", "/dev/da1"]).is_err());
        assert!(parse_args(["--first-boot", "--disk", "/dev/da1"]).is_err());
        assert!(parse_args(["--restore-begin", "--disk", "/dev/da1", "--recovery-file", "/tmp/r", "--demo"]).is_err());
        assert!(parse_args(["--first-boot-cli", "--oobe-file", "/o", "--passcode-file", "/p", "--recovery-file", "/r", "--recovery-out", "/x"]).is_err());
        assert!(matches!(
            parse_args(["--first-boot-cli", "--oobe-file", "/o", "--passcode-file", "/p", "--recovery-file", "/r"]).unwrap(),
            Command::FirstBootCli { recovery_in: Some(_), recovery_out: None, .. }
        ));
    }

    #[test]
    fn headless_first_boot_cli_and_recover_cli_end_to_end() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("headless-cli-e2e");
        let oobe_path = dir.join("oobe-pending.toml");
        let oobe_toml = "schema = 1\nusername = \"alice\"\nfull_name = \"Alice\"\ntpm_tier_detected = \"M\"\n";
        std::fs::write(&oobe_path, oobe_toml).unwrap();

        let pass_ok = dir.join("pass1.txt");
        std::fs::write(&pass_ok, b"Atrium-Vault-2026!\n").unwrap();
        std::fs::set_permissions(&pass_ok, std::fs::Permissions::from_mode(0o600)).unwrap();

        let pass_bad_mode = dir.join("pass-0644.txt");
        std::fs::write(&pass_bad_mode, b"Atrium-Vault-2026!\n").unwrap();
        std::fs::set_permissions(&pass_bad_mode, std::fs::Permissions::from_mode(0o644)).unwrap();

        let pass_short = dir.join("pass-short.txt");
        std::fs::write(&pass_short, b"short\n").unwrap();
        std::fs::set_permissions(&pass_short, std::fs::Permissions::from_mode(0o600)).unwrap();

        let pass_link = dir.join("pass-link.txt");
        std::os::unix::fs::symlink(&pass_ok, &pass_link).unwrap();

        let rec_out = dir.join("recovery.txt");
        let backend = DemoEnrollmentBackend::new();

        // Fail closed on 0644 passcode, symlink passcode, and <8-char passcode;
        // none of these may seal the vault or delete oobe-pending.toml.
        assert!(run_first_boot_cli(&oobe_path, &pass_bad_mode, Some(&rec_out), &backend).is_err());
        assert!(run_first_boot_cli(&oobe_path, &pass_link, Some(&rec_out), &backend).is_err());
        assert!(run_first_boot_cli(&oobe_path, &pass_short, Some(&rec_out), &backend).is_err());
        assert!(backend.record().is_none());
        assert!(oobe_path.exists());
        assert!(!rec_out.exists());

        // Fail closed if recovery_out already exists (must not overwrite or seal).
        let existing_out = dir.join("existing.txt");
        std::fs::write(&existing_out, b"sentinel").unwrap();
        assert!(run_first_boot_cli(&oobe_path, &pass_ok, Some(&existing_out), &backend).is_err());
        assert_eq!(std::fs::read(&existing_out).unwrap(), b"sentinel");
        assert!(backend.record().is_none());
        assert!(oobe_path.exists());

        // Happy path: run_first_boot_cli seals vault, writes 0600 recovery file, removes oobe-pending.toml.
        run_first_boot_cli(&oobe_path, &pass_ok, Some(&rec_out), &backend).unwrap();
        assert!(!oobe_path.exists(), "oobe-pending.toml must be removed");
        assert!(rec_out.is_file(), "recovery output file must be created");
        let rec_mode = std::fs::metadata(&rec_out).unwrap().mode() & 0o777;
        assert_eq!(rec_mode, 0o600, "recovery output file must be mode 0600");

        let rec_text = std::fs::read_to_string(&rec_out).unwrap();
        assert!(rec_text.ends_with('\n'));
        let rec_code = rec_text.trim_end_matches('\n');
        assert_eq!(rec_code.len(), 35, "6x5 Crockford code with hyphens is 35 chars");
        assert!(decode_recovery_code(rec_code).is_ok());

        let seal_rec = backend.record().expect("seal_vault must be called");
        assert_eq!(seal_rec.username, "alice");
        assert_eq!(seal_rec.passcode_len, "Atrium-Vault-2026!".len());
        assert!(seal_rec.recovery_code_valid);
        assert_eq!(seal_rec.derived_key_len, 32);

        // Prepare new passcode files for run_recover_cli.
        let new_pass_ok = dir.join("pass2.txt");
        std::fs::write(&new_pass_ok, b"Rotated-Vault-2026!\r\n").unwrap();
        std::fs::set_permissions(&new_pass_ok, std::fs::Permissions::from_mode(0o600)).unwrap();

        // Corrupt recovery code (flip first character) must fail closed.
        let mut corrupt_chars: Vec<char> = rec_code.chars().collect();
        corrupt_chars[0] = if corrupt_chars[0] == '0' { '1' } else { '0' };
        let corrupt_code: String = corrupt_chars.into_iter().collect();
        let corrupt_rec_file = dir.join("corrupt-recovery.txt");
        std::fs::write(&corrupt_rec_file, format!("{corrupt_code}\n")).unwrap();
        assert!(run_recover_cli("alice", &corrupt_rec_file, &new_pass_ok, &backend).is_err());
        assert!(backend.recover_record().is_none());

        // Different valid-checksum recovery code (wrong secret) must fail closed against sealed vault.
        let other_code = RecoverySecret::generate().unwrap().encode_code();
        let other_rec_file = dir.join("other-recovery.txt");
        std::fs::write(&other_rec_file, format!("{}\n", other_code.as_str())).unwrap();
        assert!(run_recover_cli("alice", &other_rec_file, &new_pass_ok, &backend).is_err());
        assert!(backend.recover_record().is_none());

        // Invalid username, world-readable new passcode, and short new passcode fail closed.
        assert!(run_recover_cli("ROOT", &rec_out, &new_pass_ok, &backend).is_err());
        assert!(run_recover_cli("bob", &rec_out, &new_pass_ok, &backend).is_err());
        assert!(run_recover_cli("alice", &rec_out, &pass_bad_mode, &backend).is_err());
        assert!(run_recover_cli("alice", &rec_out, &pass_short, &backend).is_err());
        assert!(backend.recover_record().is_none());

        // Happy path: valid recovery code from first-boot-cli recovers vault cleanly.
        run_recover_cli("alice", &rec_out, &new_pass_ok, &backend).unwrap();
        let rec_rec = backend
            .recover_record()
            .expect("recover_vault must be called");
        assert_eq!(rec_rec.username, "alice");
        assert_eq!(rec_rec.new_passcode_len, "Rotated-Vault-2026!".len());
        assert!(rec_rec.recovery_code_valid);
        assert_eq!(rec_rec.derived_key_len, 32);

        // Also verify stdout-only recovery_out=None path seals and removes oobe-pending.toml.
        std::fs::write(&oobe_path, oobe_toml).unwrap();
        let backend_stdout = DemoEnrollmentBackend::new();
        run_first_boot_cli(&oobe_path, &pass_ok, None, &backend_stdout).unwrap();
        assert!(!oobe_path.exists());
        assert!(backend_stdout.record().is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ────────────────────────────────────────────────────────────────────────
    // 6. Account Provisioning (--provision-account) & rc.d/atrium-oobe tests
    // ────────────────────────────────────────────────────────────────────────

    struct MockProvisionOps {
        users: std::sync::Mutex<std::collections::BTreeMap<String, (u32, u32)>>,
        groups: std::sync::Mutex<std::collections::BTreeMap<String, u32>>,
        next_uid: std::sync::atomic::AtomicU32,
        next_gid: std::sync::atomic::AtomicU32,
        created_users: std::sync::Mutex<Vec<(String, String, PathBuf)>>,
        created_groups: std::sync::Mutex<Vec<String>>,
        chown_calls: std::sync::Mutex<Vec<(PathBuf, u32, u32)>>,
    }

    impl MockProvisionOps {
        fn new(with_ostiarius: bool) -> Self {
            let mut users = std::collections::BTreeMap::new();
            if with_ostiarius {
                users.insert("_ostiarius".to_string(), (50093, 50093));
            }
            Self {
                users: std::sync::Mutex::new(users),
                groups: std::sync::Mutex::new(std::collections::BTreeMap::new()),
                next_uid: std::sync::atomic::AtomicU32::new(1001),
                next_gid: std::sync::atomic::AtomicU32::new(1001),
                created_users: std::sync::Mutex::new(Vec::new()),
                created_groups: std::sync::Mutex::new(Vec::new()),
                chown_calls: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn recorded_owner(&self, path: &Path) -> Option<(u32, u32)> {
            self.chown_calls
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|(p, _, _)| p == path)
                .map(|(_, u, g)| (*u, *g))
        }

        fn recorded_temp_owner(&self, dir: &Path, prefix: &str) -> Option<(u32, u32)> {
            self.chown_calls
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|(p, _, _)| {
                    p.parent() == Some(dir)
                        && p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with(prefix))
                })
                .map(|(_, u, g)| (*u, *g))
        }
    }

    impl crate::provision::ProvisionOps for MockProvisionOps {
        fn lookup_user(&self, user: &str) -> Result<Option<(u32, u32)>, String> {
            Ok(self.users.lock().unwrap().get(user).copied())
        }

        fn create_user(
            &self,
            user: &str,
            full_name: &str,
            home_dir: &Path,
        ) -> Result<(u32, u32), String> {
            let uid = self.next_uid.fetch_add(1, Ordering::Relaxed);
            let gid = uid;
            std::fs::create_dir_all(home_dir).map_err(|e| e.to_string())?;
            self.users
                .lock()
                .unwrap()
                .insert(user.to_string(), (uid, gid));
            self.created_users.lock().unwrap().push((
                user.to_string(),
                full_name.to_string(),
                home_dir.to_path_buf(),
            ));
            Ok((uid, gid))
        }

        fn lookup_group(&self, group: &str) -> Result<Option<u32>, String> {
            Ok(self.groups.lock().unwrap().get(group).copied())
        }

        fn create_group(&self, group: &str) -> Result<u32, String> {
            let gid = self.next_gid.fetch_add(1, Ordering::Relaxed);
            self.groups.lock().unwrap().insert(group.to_string(), gid);
            self.created_groups.lock().unwrap().push(group.to_string());
            Ok(gid)
        }

        fn chown_path(&self, path: &Path, uid: u32, gid: u32) -> Result<(), String> {
            self.chown_calls
                .lock()
                .unwrap()
                .push((path.to_path_buf(), uid, gid));
            Ok(())
        }

        fn verify_dir_owner(&self, _path: &Path, _expected_uid: u32) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn cli_parses_provision_account_and_rejects_bad_flags() {
        use crate::provision::{
            resolve_oobe_pending_path_in, DEFAULT_HANDOFF_DIR, DEFAULT_HANDOFF_USER,
            DEFAULT_HOME_BASE, DEFAULT_POLICY_DIR,
        };
        use crate::oobe_config::DEFAULT_OOBE_PENDING_PATH;

        assert!(USAGE.contains("--provision-account"));

        // Defaults
        assert_eq!(
            parse_args(["--provision-account"]).unwrap(),
            Command::ProvisionAccount {
                oobe_file: PathBuf::from(DEFAULT_OOBE_PENDING_PATH),
                policy_dir: PathBuf::from(DEFAULT_POLICY_DIR),
                home_base: PathBuf::from(DEFAULT_HOME_BASE),
                handoff_dir: Some(PathBuf::from(DEFAULT_HANDOFF_DIR)),
                handoff_user: Some(DEFAULT_HANDOFF_USER.to_string()),
            }
        );

        // Explicit overrides
        assert_eq!(
            parse_args([
                "--provision-account",
                "--oobe-file",
                "/tmp/oobe.toml",
                "--policy-dir",
                "/tmp/pol",
                "--home-base",
                "/tmp/homes",
                "--handoff-dir",
                "/tmp/handoff",
                "--handoff-user",
                "_custom_ost",
            ])
            .unwrap(),
            Command::ProvisionAccount {
                oobe_file: PathBuf::from("/tmp/oobe.toml"),
                policy_dir: PathBuf::from("/tmp/pol"),
                home_base: PathBuf::from("/tmp/homes"),
                handoff_dir: Some(PathBuf::from("/tmp/handoff")),
                handoff_user: Some("_custom_ost".to_string()),
            }
        );

        // --no-handoff clears both handoff_dir and handoff_user
        assert_eq!(
            parse_args(["--provision-account", "--no-handoff"]).unwrap(),
            Command::ProvisionAccount {
                oobe_file: PathBuf::from(DEFAULT_OOBE_PENDING_PATH),
                policy_dir: PathBuf::from(DEFAULT_POLICY_DIR),
                home_base: PathBuf::from(DEFAULT_HOME_BASE),
                handoff_dir: None,
                handoff_user: None,
            }
        );

        // Missing flag values
        for flag in [
            "--oobe-file",
            "--policy-dir",
            "--home-base",
            "--handoff-dir",
            "--handoff-user",
        ] {
            assert_eq!(
                parse_args(["--provision-account", flag]),
                Err(CliError::MissingValue(flag))
            );
            assert_eq!(
                parse_args(["--provision-account", flag, ""]),
                Err(CliError::MissingValue(flag))
            );
        }

        // Bad --handoff-user
        for bad in ["root", "toor", "ROOT", "../evil", "bad;user", "-dash"] {
            assert_eq!(
                parse_args(["--provision-account", "--handoff-user", bad]),
                Err(CliError::InvalidHandoffUser(bad.to_string()))
            );
        }

        // --no-handoff conflict
        assert_eq!(
            parse_args(["--provision-account", "--no-handoff", "--handoff-dir", "/tmp/h"]),
            Err(CliError::ConflictingHandoffFlags)
        );
        assert_eq!(
            parse_args([
                "--provision-account",
                "--handoff-user",
                "_ostiarius",
                "--no-handoff"
            ]),
            Err(CliError::ConflictingHandoffFlags)
        );

        // Mode & flag exclusions
        assert_eq!(
            parse_args(["--provision-account", "--first-boot"]),
            Err(CliError::ConflictingModes)
        );
        assert_eq!(
            parse_args(["--provision-account", "--demo"]),
            Err(CliError::FlagNotAllowedForMode("--demo"))
        );
        assert_eq!(
            parse_args(["--first-boot", "--policy-dir", "/tmp/pol"]),
            Err(CliError::FlagNotAllowedForMode("--policy-dir"))
        );

        // Default oobe-pending resolution helper prefers handoff if present (non-symlink), else primary.
        let dir = temp_dir("resolve-oobe-default");
        let primary = dir.join("oobe-pending.toml");
        let handoff = dir.join("oobe").join("oobe-pending.toml");
        std::fs::create_dir_all(handoff.parent().unwrap()).unwrap();
        std::fs::write(&primary, "schema = 1\nusername = \"alice\"\n").unwrap();
        assert_eq!(resolve_oobe_pending_path_in(&handoff, &primary), primary);
        std::fs::write(&handoff, "schema = 1\nusername = \"alice\"\n").unwrap();
        assert_eq!(resolve_oobe_pending_path_in(&handoff, &primary), handoff);
        // Symlinked handoff is ignored -> falls back to primary.
        std::fs::remove_file(&handoff).unwrap();
        std::os::unix::fs::symlink(&primary, &handoff).unwrap();
        assert_eq!(resolve_oobe_pending_path_in(&handoff, &primary), primary);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provision_account_validates_config_colours_groups_and_symlinks() {
        use crate::provision::{
            map_persona_colour, persona_group, provision_account, ProvisionConfig, ProvisionError,
        };

        // Colour token mappings (all 8 canonical colours)
        assert_eq!(map_persona_colour("teal"), Some("teal"));
        assert_eq!(map_persona_colour("blue"), Some("blue"));
        assert_eq!(map_persona_colour("indigo"), Some("purple"));
        assert_eq!(map_persona_colour("purple"), Some("purple"));
        assert_eq!(map_persona_colour("violet"), Some("pink"));
        assert_eq!(map_persona_colour("pink"), Some("pink"));
        assert_eq!(map_persona_colour("rose"), Some("red"));
        assert_eq!(map_persona_colour("red"), Some("red"));
        assert_eq!(map_persona_colour("amber"), Some("orange"));
        assert_eq!(map_persona_colour("orange"), Some("orange"));
        assert_eq!(map_persona_colour("emerald"), Some("green"));
        assert_eq!(map_persona_colour("green"), Some("green"));
        assert_eq!(map_persona_colour("slate"), Some("yellow"));
        assert_eq!(map_persona_colour("yellow"), Some("yellow"));
        assert_eq!(map_persona_colour("neon"), None);

        // Persona group parity with portcullisd/src/home.rs:554
        assert_eq!(persona_group("alice", "work"), "files-alice-work");
        let long = persona_group("alice", "a-very-long-persona-name-indeed");
        assert!(long.len() <= 32 && long.starts_with("files-alice-"));
        assert_eq!(
            long,
            persona_group("alice", "a-very-long-persona-name-indeed")
        );

        let dir = temp_dir("provision-validation");
        let oobe_file = dir.join("oobe-pending.toml");
        let base_cfg = || ProvisionConfig {
            oobe_file: oobe_file.clone(),
            policy_dir: dir.join("policy"),
            home_base: dir.join("home"),
            handoff_dir: Some(dir.join("oobe")),
            handoff_user: Some("_ostiarius".to_string()),
        };

        // Reserved usernames rejected with exit 2 (Config)
        for reserved in ["root", "toor", "daemon", "wheel", "nobody"] {
            std::fs::write(
                &oobe_file,
                format!("schema = 1\nusername = \"{reserved}\"\nfull_name = \"Test\"\n"),
            )
            .unwrap();
            let ops = MockProvisionOps::new(true);
            let err = provision_account(&base_cfg(), &ops).unwrap_err();
            assert_eq!(err.exit_code(), 2, "reserved {reserved} must exit 2");
            assert!(ops.created_users.lock().unwrap().is_empty());
        }

        // Colon in full_name rejected with exit 2
        std::fs::write(
            &oobe_file,
            "schema = 1\nusername = \"alice\"\nfull_name = \"Alice:Admin\"\n",
        )
        .unwrap();
        let ops = MockProvisionOps::new(true);
        assert_eq!(
            provision_account(&base_cfg(), &ops).unwrap_err().exit_code(),
            2
        );

        // Invalid work_persona name ("personal") and unknown color_token rejected with exit 2
        std::fs::write(
            &oobe_file,
            "schema = 1\nusername = \"alice\"\n[work_persona]\nname = \"personal\"\ncolor_token = \"amber\"\n",
        )
        .unwrap();
        assert_eq!(
            provision_account(&base_cfg(), &MockProvisionOps::new(true))
                .unwrap_err()
                .exit_code(),
            2
        );
        std::fs::write(
            &oobe_file,
            "schema = 1\nusername = \"alice\"\n[work_persona]\nname = \"work\"\ncolor_token = \"neon\"\n",
        )
        .unwrap();
        assert_eq!(
            provision_account(&base_cfg(), &MockProvisionOps::new(true))
                .unwrap_err()
                .exit_code(),
            2
        );

        // Symlinked oobe-pending.toml rejected with exit 2
        let real_file = dir.join("real.toml");
        std::fs::write(&real_file, "schema = 1\nusername = \"alice\"\n").unwrap();
        std::fs::remove_file(&oobe_file).unwrap();
        std::os::unix::fs::symlink(&real_file, &oobe_file).unwrap();
        let ops = MockProvisionOps::new(true);
        let err = provision_account(&base_cfg(), &ops).unwrap_err();
        assert!(matches!(err, ProvisionError::Config(_)));
        assert_eq!(err.exit_code(), 2);
        assert!(ops.created_users.lock().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provision_account_end_to_end_work_persona_scratch_handoff_and_idempotent() {
        use crate::provision::{
            provision_account, ProvisionConfig, ProvisionError, FOLDERS, SCRATCH_WORKSPACE_TOML,
        };

        let dir = temp_dir("provision-e2e");
        let oobe_file = dir.join("oobe-pending.toml");
        let policy_dir = dir.join("policy");
        let home_base = dir.join("home");
        let handoff_dir = dir.join("oobe");

        let oobe_toml = "\
schema = 1
username = \"alice\"
full_name = \"Alice Atrium\"
hostname = \"alice-atrium\"
timezone = \"UTC\"
keymap = \"us\"
use_24h_clock = true
enable_scratch_workspace = true
gpu_trial_armed = false
tpm_tier_detected = \"N\"

[work_persona]
name = \"work\"
color_token = \"amber\"
cross_persona_crossing = false
";
        std::fs::write(&oobe_file, oobe_toml).unwrap();

        let cfg = ProvisionConfig {
            oobe_file: oobe_file.clone(),
            policy_dir: policy_dir.clone(),
            home_base: home_base.clone(),
            handoff_dir: Some(handoff_dir.clone()),
            handoff_user: Some("_ostiarius".to_string()),
        };

        let ops = MockProvisionOps::new(true);
        let outcome = provision_account(&cfg, &ops).unwrap();
        assert_eq!(outcome.user, "alice");
        assert_eq!(outcome.uid, 1001);
        assert_eq!(outcome.files_group, "files-alice");
        assert_eq!(outcome.work_persona.as_deref(), Some("work"));
        assert_eq!(outcome.work_colour.as_deref(), Some("orange"));
        assert!(outcome.scratch);
        let expected_handoff = handoff_dir.join("oobe-pending.toml");
        assert_eq!(outcome.handoff.as_ref(), Some(&expected_handoff));
        assert_eq!(
            outcome.format_summary(),
            format!(
                "oobe_provision=ok user=alice uid=1001 files_group=files-alice work_persona=work work_colour=orange scratch=1 handoff={}",
                expected_handoff.display()
            )
        );

        // Verify home & folders modes and recorded owners
        let home = home_base.join("alice");
        assert_eq!(std::fs::metadata(&home).unwrap().mode() & 0o7777, 0o700);
        assert_eq!(ops.recorded_owner(&home), Some((1001, 1001)));

        let atrium = home.join(".atrium");
        assert_eq!(std::fs::metadata(&atrium).unwrap().mode() & 0o7777, 0o755);
        assert_eq!(ops.recorded_owner(&atrium), Some((0, 0)));

        let files_gid = ops.groups.lock().unwrap()["files-alice"];
        for f in FOLDERS {
            let p = home.join(f);
            assert_eq!(std::fs::metadata(&p).unwrap().mode() & 0o7777, 0o2770);
            assert_eq!(ops.recorded_owner(&p), Some((1001, files_gid)));
        }

        // Verify work persona dirs & policy.toml
        let work_gid = ops.groups.lock().unwrap()["files-alice-work"];
        let personas_root = atrium.join("personas");
        let work_dir = personas_root.join("work");
        assert_eq!(
            std::fs::metadata(&personas_root).unwrap().mode() & 0o7777,
            0o755
        );
        assert_eq!(
            std::fs::metadata(&work_dir).unwrap().mode() & 0o7777,
            0o755
        );
        assert_eq!(ops.recorded_owner(&personas_root), Some((0, 0)));
        assert_eq!(ops.recorded_owner(&work_dir), Some((0, 0)));
        for f in FOLDERS {
            let p = work_dir.join(f);
            assert_eq!(std::fs::metadata(&p).unwrap().mode() & 0o7777, 0o2770);
            assert_eq!(ops.recorded_owner(&p), Some((1001, work_gid)));
        }

        let user_pol_dir = policy_dir.join("alice");
        let pol_file = user_pol_dir.join("policy.toml");
        assert_eq!(
            std::fs::metadata(&user_pol_dir).unwrap().mode() & 0o7777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&pol_file).unwrap().mode() & 0o7777,
            0o600
        );
        assert_eq!(ops.recorded_owner(&user_pol_dir), Some((0, 0)));
        assert_eq!(ops.recorded_owner(&pol_file), Some((0, 0)));
        let pol = portcullis_policy::Policy::load(&pol_file).unwrap();
        assert_eq!(
            pol.personas.get("work").map(|d| d.colour.as_str()),
            Some("orange")
        );
        assert!(pol.crossings.is_empty());

        // Verify scratch workspace layout & workspace.toml
        let ws_root = atrium.join("workspaces");
        let scratch = ws_root.join("scratch");
        let scratch_work = scratch.join("work");
        let scratch_state = scratch.join(".state");
        let scratch_state_root = scratch_state.join("root");
        let ws_toml = scratch_state.join("workspace.toml");
        assert_eq!(
            std::fs::metadata(&ws_root).unwrap().mode() & 0o7777,
            0o750
        );
        assert_eq!(ops.recorded_owner(&ws_root), Some((0, files_gid)));
        assert_eq!(
            std::fs::metadata(&scratch).unwrap().mode() & 0o7777,
            0o750
        );
        assert_eq!(ops.recorded_owner(&scratch), Some((0, files_gid)));
        assert_eq!(
            std::fs::metadata(&scratch_work).unwrap().mode() & 0o7777,
            0o2770
        );
        assert_eq!(ops.recorded_owner(&scratch_work), Some((1001, files_gid)));
        assert_eq!(
            std::fs::metadata(&scratch_state).unwrap().mode() & 0o7777,
            0o700
        );
        assert_eq!(ops.recorded_owner(&scratch_state), Some((0, 0)));
        assert_eq!(
            std::fs::metadata(&scratch_state_root).unwrap().mode() & 0o7777,
            0o755
        );
        assert_eq!(ops.recorded_owner(&scratch_state_root), Some((0, 0)));
        assert_eq!(std::fs::metadata(&ws_toml).unwrap().mode() & 0o7777, 0o600);
        assert_eq!(
            ops.recorded_temp_owner(&scratch_state, ".workspace.toml.tmp."),
            Some((0, 0))
        );
        assert_eq!(
            std::fs::read_to_string(&ws_toml).unwrap(),
            SCRATCH_WORKSPACE_TOML
        );

        // Verify handoff file & original unlinked
        assert!(!oobe_file.exists(), "original oobe_file must be unlinked");
        assert!(expected_handoff.is_file());
        assert_eq!(
            std::fs::metadata(&handoff_dir).unwrap().mode() & 0o7777,
            0o700
        );
        assert_eq!(ops.recorded_owner(&handoff_dir), Some((50093, 50093)));
        assert_eq!(
            std::fs::metadata(&expected_handoff).unwrap().mode() & 0o7777,
            0o600
        );
        assert_eq!(
            ops.recorded_temp_owner(&handoff_dir, ".oobe-pending.toml.tmp."),
            Some((50093, 50093))
        );
        assert_eq!(
            std::fs::read_to_string(&expected_handoff).unwrap(),
            oobe_toml
        );

        // Idempotent re-run after original oobe_file was unlinked:
        // modify workspace.toml slightly to prove it is preserved on re-run.
        let custom_ws = "name = \"scratch\"\ntoolchain = \"rust\"\npersona = \"personal\"\nnetwork = \"none\"\nuses = []\nobject-cache = false\nlayers = []\n";
        std::fs::write(&ws_toml, custom_ws).unwrap();
        let outcome2 = provision_account(&cfg, &ops).unwrap();
        assert_eq!(outcome2.uid, 1001);
        assert_eq!(ops.created_users.lock().unwrap().len(), 1);
        assert_eq!(ops.created_groups.lock().unwrap().len(), 2);
        assert_eq!(std::fs::read_to_string(&ws_toml).unwrap(), custom_ws);

        // Policy colour conflict fails closed with exit 2
        let mut bad_pol = portcullis_policy::Policy::load(&pol_file).unwrap();
        bad_pol.set_persona_colour("work", "blue").unwrap();
        bad_pol.save(&pol_file).unwrap();
        let err = provision_account(&cfg, &ops).unwrap_err();
        assert!(matches!(err, ProvisionError::Config(_)));
        assert_eq!(err.exit_code(), 2);

        // --no-handoff leaves oobe_file intact and reports handoff=none
        let oobe2 = dir.join("oobe-no-handoff.toml");
        std::fs::write(&oobe2, "schema = 1\nusername = \"bob\"\nfull_name = \"Bob\"\n").unwrap();
        let cfg_no_handoff = ProvisionConfig {
            oobe_file: oobe2.clone(),
            policy_dir: policy_dir.clone(),
            home_base: home_base.clone(),
            handoff_dir: None,
            handoff_user: None,
        };
        let out_bob = provision_account(&cfg_no_handoff, &ops).unwrap();
        assert!(oobe2.exists());
        assert!(out_bob.handoff.is_none());
        assert_eq!(out_bob.work_persona, None);
        assert_eq!(out_bob.work_colour, None);
        assert!(!out_bob.scratch);
        assert_eq!(
            out_bob.format_summary(),
            "oobe_provision=ok user=bob uid=1002 files_group=files-bob work_persona=none work_colour=none scratch=0 handoff=none"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rc_d_atrium_oobe_script_validates_and_invokes_provision_account() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        let script_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("etc")
            .join("rc.d")
            .join("atrium-oobe");
        assert!(script_path.is_file(), "etc/rc.d/atrium-oobe must exist");
        let mode = std::fs::metadata(&script_path).unwrap().mode() & 0o777;
        assert_eq!(mode & 0o111, 0o111, "etc/rc.d/atrium-oobe must be executable");

        let syn = Command::new("sh")
            .arg("-n")
            .arg(&script_path)
            .output()
            .expect("sh -n");
        assert!(
            syn.status.success(),
            "sh -n failed: {}",
            String::from_utf8_lossy(&syn.stderr)
        );

        let script_src = std::fs::read_to_string(&script_path).unwrap();
        assert!(script_src.contains("# PROVIDE: atrium_oobe"));
        assert!(script_src.contains("# REQUIRE: FILESYSTEMS atrium_gpu_trial"));
        assert!(script_src.contains("# BEFORE: LOGIN"));
        assert!(script_src.contains("rcvar=\"oobe_pending\""));
        assert!(
            !script_src.lines().any(|l| {
                let t = l.trim();
                !t.starts_with('#') && t.contains("eval ")
            }),
            "rc.d script must never use eval"
        );

        let dir = temp_dir("rc-atrium-oobe");
        let stub_rc_subr = dir.join("rc.subr");
        std::fs::write(
            &stub_rc_subr,
            "load_rc_config() { :; }\nrun_rc_command() { eval \"$start_cmd\"; }\nwarn() { printf 'WARN: %s\\n' \"$*\" >&2; }\n",
        )
        .unwrap();
        let patched = script_src.replace(
            ". /etc/rc.subr",
            &format!(". \"{}\"", stub_rc_subr.display()),
        );
        let test_script = dir.join("atrium-oobe.test.sh");
        std::fs::write(&test_script, patched).unwrap();

        let arg_log = dir.join("args.log");
        let fake_oobe = dir.join("atrium-oobe");
        std::fs::write(
            &fake_oobe,
            format!("#!/bin/sh\necho \"$*\" >> \"{}\"\n", arg_log.display()),
        )
        .unwrap();
        std::fs::set_permissions(&fake_oobe, std::fs::Permissions::from_mode(0o755)).unwrap();

        let pending = dir.join("oobe-pending.toml");
        let handoff = dir.join("oobe-handoff.toml");

        // 1. Neither marker exists -> no invocation, exit 0
        let out = Command::new("sh")
            .arg(&test_script)
            .arg("start")
            .env("oobe_pending", "YES")
            .env("atrium_oobe_bin", &fake_oobe)
            .env("atrium_oobe_pending", &pending)
            .env("atrium_oobe_handoff", &handoff)
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(!arg_log.exists());

        // 2. Pending marker exists -> runs --provision-account
        std::fs::write(&pending, "schema = 1\nusername = \"alice\"\n").unwrap();
        let out = Command::new("sh")
            .arg(&test_script)
            .arg("start")
            .env("oobe_pending", "YES")
            .env("atrium_oobe_bin", &fake_oobe)
            .env("atrium_oobe_pending", &pending)
            .env("atrium_oobe_handoff", &handoff)
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(
            std::fs::read_to_string(&arg_log).unwrap().trim(),
            "--provision-account"
        );

        // 3. Symlinked marker -> refused (non-zero, does not invoke binary)
        let _ = std::fs::remove_file(&arg_log);
        let _ = std::fs::remove_file(&pending);
        std::fs::write(&handoff, "schema = 1\nusername = \"alice\"\n").unwrap();
        std::os::unix::fs::symlink(&handoff, &pending).unwrap();
        let out = Command::new("sh")
            .arg(&test_script)
            .arg("start")
            .env("oobe_pending", "YES")
            .env("atrium_oobe_bin", &fake_oobe)
            .env("atrium_oobe_pending", &pending)
            .env("atrium_oobe_handoff", &handoff)
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(!arg_log.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_boot_maybe_import_fde_master_key_handles_inactive_and_idempotent_exists() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;

        let dir = temp_dir("fde-import");
        let sock = dir.join("arcad.sock");

        // Inactive FDE skips connecting cleanly.
        assert_eq!(
            crate::first_boot::maybe_import_fde_master_key_with(&sock, || false).unwrap(),
            false
        );

        let listener = UnixListener::bind(&sock).unwrap();
        let handle = std::thread::spawn(move || {
            for st in [(0u8, vec![0u8; 21]), (10u8, Vec::new())] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut len_b = [0u8; 4];
                stream.read_exact(&mut len_b).unwrap();
                let n = u32::from_le_bytes(len_b) as usize;
                let mut body = vec![0u8; n];
                stream.read_exact(&mut body).unwrap();
                assert_eq!(u16::from_le_bytes([body[0], body[1]]), atrium_fde::client::op::FDE_IMPORT);
                let reply_len = (1 + st.1.len()) as u32;
                stream.write_all(&reply_len.to_le_bytes()).unwrap();
                stream.write_all(&[st.0]).unwrap();
                stream.write_all(&st.1).unwrap();
            }
        });

        assert_eq!(
            crate::first_boot::maybe_import_fde_master_key_with(&sock, || true).unwrap(),
            true
        );
        assert_eq!(
            crate::first_boot::maybe_import_fde_master_key_with(&sock, || true).unwrap(),
            false
        );
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
