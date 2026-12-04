//! `atrium-oobe` — Atrium OS First-Boot OOBE, 15 s Trusted GPU Trial Sheet,
//! and RC-Stage GPU Boot Decision CLI (`docs/spec/conditor.md` §4.3 & §6.2).

pub mod boot_decide;
pub mod cli;
pub mod first_boot;
pub mod gpu_trial_sheet;
pub mod oobe_config;

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;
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
    use crate::cli::{parse_args, CliError, Command};
    use crate::first_boot::{
        build_first_boot_app, first_boot_layout, validate_passcode, DefaultRecoveryHooks,
        DemoEnrollmentBackend, OobeStep, PasscodeStrength,
    };
    use crate::gpu_trial_sheet::{
        build_gpu_trial_app, sheet_layout, DemoGpuTrialBackend, GpuTrialOutcome,
        LatchGpuTrialBackend, EXIT_CONFIRMED, EXIT_REVERTED, SHEET_H, SHEET_W,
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
                }
                _ => {}
            }
        }
        assert!(saw_bg_window, "missing fullscreen bg_window() trusted surface");
        assert!(saw_lock_key_mark, "missing AppMark(LOCK_KEY) glyph");
        assert!(saw_tier_n_warning, "Tier N must display warning_fg badge");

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
        assert!(ctrl.action_feedback.get_cloned().contains("printing"));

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
}
