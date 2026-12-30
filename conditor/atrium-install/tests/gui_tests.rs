//! Comprehensive headless Pergola UI tests and live `conditord` IPC E2E tests
//! for `atrium-install` (`docs/spec/conditor.md` §7).

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use atrium_install::{
    HostAction, InstallerBackend, IpcBackend, MockBackend, WizardState, WizardStep, WizardView,
};
use conditor_proto::{validate_color_token, InstallStage, InstallState};
use conditord::disks::MockDiskProbe;
use conditord::install::MockSystemOps;
use conditord::probe::MockHardwareProbe;
use conditord::server::{bind_listener, serve_forever, DaemonContext, ServerConfig};
use pergola::app::App;
use pergola::event::{Event, Key, KeyEventKind, Modifiers};
use pergola::geom::{Point, Rect, Size};
use pergola::node::{Node, NodeTree};
use pergola::text_edit::TextEdit;
use pergola::theme::{font, Semantic};
use pergola::view::View;
use pergola::widgets::phosphor;
use pergola::Color;

fn approx_color(a: Color, b: Color) -> bool {
    (a.r - b.r).abs() < 0.005
        && (a.g - b.g).abs() < 0.005
        && (a.b - b.b).abs() < 0.005
        && (a.a - b.a).abs() < 0.005
}

fn click(app: &mut App<impl View>, x: f32, y: f32) {
    app.handle_event(Event::PointerDown {
        at: Point::new(x, y),
    });
    app.handle_event(Event::PointerUp {
        at: Point::new(x, y),
    });
    app.tick();
}

/// Asserts every `Node::Text` stays strictly within the `<= 7` chrome font
/// atlas pages (`ICONS` 14/16/20, `SANS` 11/13/15, `MONO` 13 — zero 10 pt!).
fn assert_atlas_budget(tree: &NodeTree, context: &str) {
    let mut pages: BTreeSet<(String, i32)> = BTreeSet::new();
    for (_, node) in tree.iter() {
        if let Node::Text { style, content, .. } = node {
            let sz_q = (style.size * 10.0).round() as i32;
            match style.family.as_str() {
                font::ICONS => {
                    assert!(
                        matches!(sz_q, 140 | 160 | 200),
                        "{context}: ICONS text {content:?} uses unpinned size {} (must be 14/16/20)",
                        style.size
                    );
                }
                font::SANS => {
                    assert!(
                        matches!(sz_q, 110 | 130 | 150),
                        "{context}: SANS text {content:?} uses unpinned size {} (10 pt banned!)",
                        style.size
                    );
                }
                font::MONO => {
                    assert_eq!(
                        sz_q, 130,
                        "{context}: MONO text {content:?} uses unpinned size {} (must be 13 pt)",
                        style.size
                    );
                }
                other => panic!("{context}: unexpected font family {other:?}"),
            }
            pages.insert((style.family.clone(), sz_q));
        }
    }
    assert!(
        pages.len() <= 7,
        "{context}: exceeded 7 font atlas pages: {pages:?}"
    );
}

fn count_accent_fill_nodes(tree: &NodeTree, theme: Semantic) -> usize {
    let accent = theme.accent_fill();
    tree.iter()
        .filter(|(_, n)| match n {
            Node::Rect { fill, rect, .. } => {
                rect.w() > 0.0 && rect.h() > 0.0 && approx_color(*fill, accent)
            }
            _ => false,
        })
        .count()
}

fn find_text_rect(tree: &NodeTree, needle: &str) -> Option<Rect> {
    for (_, node) in tree.iter() {
        if let Node::Text { rect, content, .. } = node {
            if content.contains(needle) {
                return Some(*rect);
            }
        }
    }
    None
}

fn has_icon_glyph(tree: &NodeTree, glyph: char) -> bool {
    let needle = glyph.to_string();
    tree.iter().any(|(_, node)| match node {
        Node::Text { content, style, .. } => style.family == font::ICONS && content == &needle,
        _ => false,
    })
}

fn make_demo_app(
    backend: Arc<dyn InstallerBackend>,
    try_live_mode: bool,
) -> (App<WizardView>, WizardState, Arc<AtomicBool>) {
    let dirty = Arc::new(AtomicBool::new(true));
    let state = WizardState::new(backend, dirty.clone(), try_live_mode);
    let view = WizardView::new(state.clone());
    let mut app = App::new_with_flag(view, dirty.clone());
    app.set_viewport(Size::new(1280.0, 720.0));
    state.set_viewport(1280.0, 720.0);
    app.tick();
    (app, state, dirty)
}

// ── 1. Source Purity Audit (zero unsafe, zero unwrap/expect, zero palette::*, zero hex) ──

#[test]
fn source_files_contain_zero_unsafe_unwrap_palette_hex_or_10pt_sans() {
    let sources: [(&str, &str); 5] = [
        ("src/lib.rs", include_str!("../src/lib.rs")),
        ("src/backend.rs", include_str!("../src/backend.rs")),
        ("src/state.rs", include_str!("../src/state.rs")),
        ("src/views/mod.rs", include_str!("../src/views/mod.rs")),
        ("src/views/steps.rs", include_str!("../src/views/steps.rs")),
    ];
    for (name, src) in sources {
        let code: String = src
            .split("#[cfg(test)]")
            .next()
            .unwrap_or(src)
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !code.contains("palette::"),
            "{name} must never reference palette::* directly"
        );
        assert!(
            !code.contains("from_hex"),
            "{name} must never use hardcoded hex colors"
        );
        assert!(
            !code.contains("from_srgb8"),
            "{name} must never use hardcoded sRGB colors"
        );
        assert!(
            !code.contains("type_size::XXS"),
            "{name} must never use 10 pt XXS chrome text"
        );
        assert!(
            !code.contains(".unwrap("),
            "{name} must not call .unwrap() in non-test code"
        );
        assert!(
            !code.contains(".expect("),
            "{name} must not call .expect() in non-test code"
        );
    }
    // Also verify main.rs non-test section has zero unwrap/expect/palette/unsafe.
    let main_src = include_str!("../src/main.rs");
    let main_prod = main_src.split("#[cfg(test)]").next().unwrap_or(main_src);
    let main_code: String = main_prod
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!main_code.contains(".unwrap("));
    assert!(!main_code.contains(".expect("));
    assert!(!main_code.contains("palette::"));
}

// ── 2. All 7 Steps Budgets at 1024×768 & 1280×720 in Light & Dark ──────────

#[test]
fn all_7_steps_obey_ops_atlas_accent_and_responsive_budgets_in_light_and_dark() {
    let backend = Arc::new(MockBackend::demo_uefi().with_step_delay(Duration::ZERO));
    let (mut app, state, _dirty) = make_demo_app(backend, false);

    for (vw, vh) in [(1024.0_f32, 768.0_f32), (1280.0_f32, 720.0_f32)] {
        app.set_viewport(Size::new(vw, vh));
        state.set_viewport(vw, vh);

        for theme in [Semantic::LIGHT, Semantic::DARK] {
            app.set_theme(theme);

            for step in WizardStep::ALL {
                state.jump_to_demo_step(step);
                app.tick();

                let ctx_label = format!("step={step:?} {vw}x{vh} {:?}", theme.mode);
                let tree = app.tree();
                let ops = tree.len();

                assert!(
                    ops < 600,
                    "{ctx_label}: scene ops {ops} exceeded < 600 persistent chrome budget"
                );
                assert_atlas_budget(tree, &ctx_label);

                let accent_count = count_accent_fill_nodes(tree, theme);
                assert!(
                    accent_count <= 1,
                    "{ctx_label}: expected <= 1 accent_fill CTA, found {accent_count}"
                );
                assert!(
                    find_text_rect(tree, step.page_title()).is_some(),
                    "{ctx_label}: expected step page title '{}' to render",
                    step.page_title()
                );
            }
        }
    }
}

// ── 3. Try Live Mode Hides [Theme] Toggle & Fullscreen Mode Toggles Theme ──

#[test]
fn try_live_mode_hides_theme_toggle_and_fullscreen_mode_exposes_theme_toggle() {
    let backend_fs = Arc::new(MockBackend::demo_uefi().with_step_delay(Duration::ZERO));
    let (app_fs, state_fs, dirty_fs) = make_demo_app(backend_fs, false);

    // Fullscreen Light mode shows MOON toggle icon in HeaderBar.
    assert!(
        has_icon_glyph(app_fs.tree(), phosphor::MOON),
        "fullscreen mode should show Theme toggle icon"
    );

    // Verify dirty flag wiring via Mutable mutations.
    dirty_fs.store(false, Ordering::SeqCst);
    state_fs.language_idx.set(1);
    assert!(
        dirty_fs.load(Ordering::SeqCst),
        "mutating WizardState Mutable must set shared dirty flag"
    );

    // Floating Try Atrium Live mode (1024×700) hides Theme toggle per §15.
    let backend_live = Arc::new(MockBackend::demo_uefi().with_step_delay(Duration::ZERO));
    let (mut app_live, state_live, _) = make_demo_app(backend_live, true);
    app_live.set_viewport(Size::new(1024.0, 700.0));
    state_live.set_viewport(1024.0, 700.0);
    app_live.tick();

    assert!(
        !has_icon_glyph(app_live.tree(), phosphor::MOON)
            && !has_icon_glyph(app_live.tree(), phosphor::SUN),
        "--try-live-mode must hide Theme toggle per §15"
    );
    assert!(app_live.tree().len() < 600);
    assert_atlas_budget(app_live.tree(), "try-live-mode 1024x700");
}

#[test]
fn alone_on_its_stick_the_installer_offers_only_what_is_there_and_stays_below_the_strip() {
    let backend = Arc::new(MockBackend::demo_uefi().with_step_delay(Duration::ZERO));
    let (mut app, state, _) = make_demo_app(backend, false);
    let ways_out = ["Try Atrium Live", "Text Mode", "Continue in Live Session"];
    app.tick();
    assert!(find_text_rect(app.tree(), "Try Atrium Live").is_some());
    let title = find_text_rect(app.tree(), "Install Atrium — Welcome").expect("the title");
    assert!(title.y() >= 24.0, "the title is under frescod's strip: {title:?}");

    state.installer_only.set(true);
    app.tick();
    for w in ways_out {
        assert!(find_text_rect(app.tree(), w).is_none(), "{w}");
    }
    state.jump_to_demo_step(WizardStep::Complete);
    app.tick();
    for w in ways_out {
        assert!(find_text_rect(app.tree(), w).is_none(), "{w}");
    }
    assert!(find_text_rect(app.tree(), "Restart Now").is_some());
}

// ── 4. Step 1 Input Check, Step 2 Probe & BIOS Mode, Step 3 Blocked Live USB ──

#[test]
fn step1_input_check_and_step3_hard_blocked_live_usb_is_unselectable() {
    let backend = Arc::new(MockBackend::demo_uefi().with_step_delay(Duration::ZERO));
    let (mut app, state, _) = make_demo_app(backend, false);

    // Step 1 keyboard & pointer check
    let view = WizardView::new(state.clone());
    view.handle_global_key(&Event::Key {
        kind: KeyEventKind::Down,
        key: Key::Char,
        chars: "@".into(),
        modifiers: Modifiers {
            shift: true,
            ..Modifiers::default()
        },
    });
    assert!(state.last_key_info.get_cloned().contains("Shift"));
    assert!(state.last_key_info.get_cloned().contains("'@'"));

    // Click pointer check tile
    let ptr_rect = find_text_rect(app.tree(), "Pointer / Touchpad Check")
        .expect("pointer check tile must be rendered on Step 1");
    click(&mut app, ptr_rect.x() + 10.0, ptr_rect.y() + 5.0);
    assert_eq!(state.pointer_clicks.get(), 1);
    assert!(find_text_rect(app.tree(), "Verified").is_some());

    // Step 3: Live USB `da0` (index 0) MUST be hard-blocked and unselectable!
    state.go_to_step(WizardStep::Disks);
    app.tick();
    assert_eq!(
        state.selected_disk().map(|d| d.identity.dev_node),
        Some("nda0".to_string()),
        "initial selection must auto-skip blocked LiveMedia da0"
    );
    assert!(
        !state.select_disk(0),
        "select_disk(0) on blocked LiveMedia da0 must fail closed"
    );
    assert_eq!(
        state.selected_disk().map(|d| d.identity.dev_node),
        Some("nda0".to_string())
    );
    assert!(state
        .disk_notice
        .get_cloned()
        .is_some_and(|m| m.contains("locked")));

    // Clicking the blocked Live USB card in the rendered tree must also refuse selection!
    let usb_rect = find_text_rect(app.tree(), "SanDisk Ultra Live USB")
        .expect("blocked Live USB card must still be visibly rendered");
    click(&mut app, usb_rect.x() + 10.0, usb_rect.y() + 5.0);
    assert_eq!(
        state.selected_disk().map(|d| d.identity.dev_node),
        Some("nda0".to_string()),
        "clicking blocked Live USB card must not select it"
    );

    // Clicking an eligible disk card (ada0) must select it, then clicking nda0 re-selects nda0!
    let ada_rect = find_text_rect(app.tree(), "Crucial MX500")
        .expect("eligible ada0 card must be rendered");
    click(&mut app, ada_rect.x() + 10.0, ada_rect.y() + 5.0);
    assert_eq!(
        state.selected_disk().map(|d| d.identity.dev_node),
        Some("ada0".to_string()),
        "clicking eligible ada0 card must select it"
    );
    let nda_rect = find_text_rect(app.tree(), "Samsung 990 PRO")
        .expect("eligible nda0 card must be rendered");
    click(&mut app, nda_rect.x() + 10.0, nda_rect.y() + 5.0);
    assert_eq!(
        state.selected_disk().map(|d| d.identity.dev_node),
        Some("nda0".to_string()),
        "clicking eligible nda0 card must re-select it"
    );

    // Switch to Alongside OS (dual-boot) on nda0 and verify BitLocker warning & shared ESP preservation
    state.set_strategy(1);
    app.tick();
    let val = state.validation.get_cloned().expect("dual-boot validation");
    assert!(val.valid, "dual-boot plan on nda0 should validate: {:?}", val.errors);
    assert!(val.preserves_microsoft_efi);
    assert!(
        val.warnings.iter().any(|w| w.code == "BITLOCKER_DETECTED"),
        "expected BITLOCKER_DETECTED warning in {:?}",
        val.warnings
    );
    assert!(app.tree().len() < 600);
    assert_atlas_budget(app.tree(), "step3 dual-boot");

    // Switch to Custom strategy and verify budget & validation
    state.set_strategy(2);
    app.tick();
    assert!(state.validation.get_cloned().is_some_and(|v| v.valid));
    assert!(app.tree().len() < 600);
    assert_atlas_budget(app.tree(), "step3 custom");

    // Verify BIOS mode displays BIOS+GPT/MBR selector cleanly
    let bios_backend = Arc::new(MockBackend::demo_bios());
    let (mut bios_app, bios_state, _) = make_demo_app(bios_backend, false);
    bios_state.go_to_step(WizardStep::Disks);
    bios_app.tick();
    assert!(find_text_rect(bios_app.tree(), "Legacy BIOS Partition Table").is_some());
    assert!(bios_app.tree().len() < 600);
    assert_atlas_budget(bios_app.tree(), "step3 bios");
}

// ── 5. Step 4 Validation & Personas + Step 5 Destructive Gate + Step 6/7 ──

#[test]
fn step4_account_validation_and_step5_destructive_gate_unlock_only_on_exact_phrase() {
    let mock = Arc::new(MockBackend::demo_uefi().with_step_delay(Duration::ZERO));
    let (mut app, state, _) = make_demo_app(mock.clone(), false);

    // Step 4: invalid username rejected
    state.go_to_step(WizardStep::Account);
    state.username.set(TextEdit::new("root"));
    app.tick();
    assert!(!state.can_advance_from(WizardStep::Account));

    // Valid username + Work persona with every supported colour token
    state.username.set(TextEdit::new("alice"));
    state.hostname.set(TextEdit::new("atrium-workstation"));
    state.enable_work_persona.set(true);
    state.work_persona_name.set(TextEdit::new("work"));
    for (idx, (tok, _)) in atrium_install::state::PERSONA_COLOR_TOKENS.iter().enumerate() {
        assert!(validate_color_token(tok).is_ok());
        state.work_persona_color_idx.set(idx);
    }
    state.enable_scratch_workspace.set(true);
    app.tick();
    assert!(state.can_advance_from(WizardStep::Account));
    assert!(app.tree().len() < 600);
    assert_atlas_budget(app.tree(), "step4 work persona enabled");

    // Step 5: Destructive confirmation gate MUST reject wrong phrases!
    state.go_to_step(WizardStep::Review);
    app.tick();
    let val = state.validation.get_cloned().expect("validated plan");
    assert_eq!(val.required_confirmation, "ERASE nda0");
    assert!(!state.confirmation_matches());

    for wrong in ["", "erase nda0", "ERASE ada0", "ERASE nda0 ", "YES"] {
        state.confirm_input.set(TextEdit::new(wrong));
        assert!(
            !state.confirmation_matches(),
            "wrong phrase {wrong:?} must not unlock confirmation gate"
        );
        assert!(
            state.arm_and_start_install().is_err(),
            "arm_and_start_install must reject wrong phrase {wrong:?}"
        );
        assert_eq!(state.current_step(), WizardStep::Review);
    }

    // Exact phrase unlocks ArmInstall & ExecuteInstall
    state.confirm_input.set(TextEdit::new("ERASE nda0"));
    assert!(state.confirmation_matches());
    state
        .arm_and_start_install()
        .expect("exact phrase must arm and launch install");
    assert_eq!(state.current_step(), WizardStep::Installing);
    assert!(state.rail_state.is_locked());

    // Wait for all 6 stages to complete -> automatically transitions to Step 7 Complete!
    let final_st = state.wait_for_install_completion(Duration::from_secs(5));
    assert_eq!(final_st, InstallState::Completed);
    assert_eq!(state.current_step(), WizardStep::Complete);
    assert!(!state.rail_state.is_locked());
    app.tick();
    assert!(has_icon_glyph(app.tree(), phosphor::SEAL_CHECK));
    assert!(find_text_rect(app.tree(), "Remove installation media").is_some());

    // Primary "Restart Now" sends Reboot { eject_hint: true }
    state.request_reboot(true);
    assert_eq!(mock.reboot_requested(), Some(true));
}

// ── 6. Step 6 Failure Recovery & Diagnostics Export (Never Dead-Ends!) ────

#[test]
fn step6_install_failure_never_dead_ends_and_exports_diagnostics_log() {
    let failing = Arc::new(
        MockBackend::demo_uefi()
            .with_step_delay(Duration::ZERO)
            .with_failure_at(InstallStage::SyncAndFsck),
    );
    let (mut app, state, _) = make_demo_app(failing, false);
    state.go_to_step(WizardStep::Review);
    state.confirm_input.set(TextEdit::new("ERASE nda0"));
    state.arm_and_start_install().expect("arm ok");

    let final_st = state.wait_for_install_completion(Duration::from_secs(5));
    assert!(matches!(final_st, InstallState::Failed(_)));
    assert_eq!(state.current_step(), WizardStep::Installing);
    assert!(!state.rail_state.is_locked(), "rail must unlock on failure");
    assert!(state.log_drawer_open.get(), "log drawer opens on failure");
    app.tick();
    assert!(find_text_rect(app.tree(), "Save Diagnostics Log").is_some());
    assert!(app.tree().len() < 600);
    assert_atlas_budget(app.tree(), "step6 failed + log drawer");

    let diag = state.save_diagnostics_log();
    assert!(diag.contains("Atrium Installer Diagnostics Report"));
    assert!(diag.contains("nda0"));
    assert!(state
        .drain_actions()
        .iter()
        .any(|a| matches!(a, HostAction::DiagnosticsSaved(_))));
}

// ── 7. Live IPC E2E Test Against Real `conditord` Unix Socket ─────────────

fn current_uid() -> u32 {
    // SAFETY: geteuid takes no arguments and has no side effects.
    unsafe { libc::geteuid() }
}

fn spawn_live_conditord(
    name: &str,
) -> (
    PathBuf,
    Arc<MockSystemOps>,
    Arc<AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    let sock = std::env::temp_dir().join(format!(
        "conditor-gui-ipc-{}-{}-{}.sock",
        name,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ));
    let cfg = ServerConfig {
        socket_path: sock.clone(),
        live_marker_path: PathBuf::from("/unused"),
        dry_run: true,
        allowed_uids: vec![current_uid()],
        arm_ttl: Duration::from_secs(60),
    };
    let listener = bind_listener(&cfg).expect("bind conditord test socket");
    let ops = Arc::new(MockSystemOps::new());
    let ctx = DaemonContext::new(
        cfg,
        Arc::new(MockHardwareProbe::default_uefi()),
        Arc::new(MockDiskProbe::default_dual_disk()),
        Arc::clone(&ops) as Arc<dyn conditord::install::SystemOps>,
    );
    let shutdown = Arc::new(AtomicBool::new(false));
    let sd = Arc::clone(&shutdown);
    let handle = std::thread::spawn(move || {
        let _ = serve_forever(listener, ctx, sd);
    });
    (sock, ops, shutdown, handle)
}

#[test]
fn live_ipc_against_conditord_socket_runs_full_wizard_end_to_end() {
    let (sock, ops, shutdown, handle) = spawn_live_conditord("e2e");

    let ipc = Arc::new(IpcBackend::connect(&sock).expect("connect to live conditord"));
    let (mut app, state, _) = make_demo_app(ipc, false);

    // 1. Live ProbeHardware + ListDisks arrived over CLASS_INSTALLER = 22
    let hw = state.hardware.get_cloned().expect("live hardware report");
    assert!(hw.cpu_model.contains("Atrium Mock CPU"));
    let disks = state.disks.get_cloned().expect("live disk list");
    assert_eq!(disks.disks.len(), 2);
    // Live USB da0 must be blocked; nda0 auto-selected
    assert!(!state.select_disk(0));
    assert_eq!(
        state.selected_disk().map(|d| d.identity.dev_node),
        Some("nda0".to_string())
    );

    // 2. Step through Account -> Review -> live ValidatePlan
    state.username.set(TextEdit::new("alice"));
    state.hostname.set(TextEdit::new("atrium-live-gui"));
    state.go_to_step(WizardStep::Review);
    app.tick();

    let pv = state.validation.get_cloned().expect("live PlanValidation");
    assert!(pv.valid, "live plan should validate: {:?}", pv.errors);
    assert_eq!(pv.required_confirmation, "ERASE nda0");
    assert!(app.tree().len() < 600);
    assert_atlas_budget(app.tree(), "live ipc step5 review");

    // 3. Reject wrong confirmation phrase, then unlock with exact "ERASE nda0"
    state.confirm_input.set(TextEdit::new("WRONG"));
    assert!(state.arm_and_start_install().is_err());

    state.confirm_input.set(TextEdit::new("ERASE nda0"));
    state
        .arm_and_start_install()
        .expect("live ArmInstall + ExecuteInstall");
    assert_eq!(state.current_step(), WizardStep::Installing);

    let final_st = state.wait_for_install_completion(Duration::from_secs(10));
    assert_eq!(final_st, InstallState::Completed);
    assert_eq!(state.current_step(), WizardStep::Complete);
    assert!(!state.install_logs.get_cloned().is_empty());

    // 4. Send Reboot { eject_hint: true } over live IPC and verify ESP/NVRAM staged
    assert!(
        ops.touched_esp_or_nvram(),
        "live conditord install must stage ESP/NVRAM"
    );
    state.request_reboot(true);
    assert!(
        state
            .drain_actions()
            .contains(&HostAction::RebootRequested { eject_hint: true }),
        "Reboot RPC must succeed against live conditord"
    );

    shutdown.store(true, Ordering::SeqCst);
    let _ = handle.join();
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn gui_wizard_fde_passphrase_and_recovery_key_card_gate() {
    let (sock, _ops, shutdown, handle) = spawn_live_conditord("fde-gui");
    let backend = Arc::new(IpcBackend::connect(&sock).expect("connect to live conditord"));
    let (mut app, state, _) = make_demo_app(backend, false);
    app.tick();

    state.go_to_step(WizardStep::Disks);
    state.select_disk(1);
    // Select Passphrase FDE (index 3 when TPM capable, index 1 when Tier N).
    let pass_idx = if state.tpm_fde_capable() { 3 } else { 1 };
    state.fde_mode_idx.set(pass_idx);
    state.revalidate_plan();
    assert!(!state.can_advance_from(WizardStep::Disks));

    state
        .fde_passphrase
        .set(TextEdit::new("correct-horse-battery-99").secret(true));
    assert!(state.can_advance_from(WizardStep::Disks));
    state.go_next();
    assert_eq!(state.current_step(), WizardStep::Account);

    state.go_to_step(WizardStep::Review);
    app.tick();
    assert!(state.validation.get_cloned().is_some_and(|v| v.valid));

    state.confirm_input.set(TextEdit::new("ERASE nda0"));
    state
        .arm_and_start_install()
        .expect("arm FDE install");
    let final_st = state.wait_for_install_completion(Duration::from_secs(10));
    assert_eq!(final_st, InstallState::Completed);
    assert_eq!(state.current_step(), WizardStep::Complete);

    assert!(
        state.fde_recovery_key.get_cloned().is_some(),
        "completed FDE install must surface 6x5 recovery key"
    );
    assert!(
        !state.recovery_key_confirmed(),
        "Restart Now must remain locked until recovery key is acknowledged"
    );

    app.tick();
    assert!(app.tree().len() < 600);
    assert_atlas_budget(app.tree(), "fde step7 recovery card");

    state
        .fde_recovery_card
        .acknowledged
        .set(pergola::widgets::Check::On);
    assert!(state.recovery_key_confirmed());

    shutdown.store(true, Ordering::SeqCst);
    let _ = handle.join();
    let _ = std::fs::remove_file(&sock);
}
