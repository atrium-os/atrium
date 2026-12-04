//! Comprehensive headless Pergola integration tests for the 4 Atrium Wizard
//! Widgets (`StepRail`, `HardwareCheckRow`, `PartitionBar`, `RecoveryKeyCard`).

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use atrium_chrome::*;
use pergola::app::App;
use pergola::event::{Event, Key, KeyEventKind, Modifiers};
use pergola::geom::{Point, Rect, Size};
use pergola::node::{Node, NodeId, NodeTree};
use pergola::reactive::Mutable;
use pergola::text_edit::TextEdit;
use pergola::theme::{font, type_size, Semantic, Weight};
use pergola::view::{Ctx, Draw, View};
use pergola::widgets::{phosphor, Check};
use pergola::Color;

fn click(app: &mut App<impl View>, x: f32, y: f32) {
    app.handle_event(Event::PointerDown {
        at: Point::new(x, y),
    });
    app.handle_event(Event::PointerUp {
        at: Point::new(x, y),
    });
    app.tick();
}

fn hover(app: &mut App<impl View>, x: f32, y: f32) {
    app.handle_event(Event::PointerMove {
        at: Point::new(x, y),
    });
    app.tick();
}

fn key_down(app: &mut App<impl View>, key: Key, chars: &str, modifiers: Modifiers) {
    app.handle_event(Event::Key {
        kind: KeyEventKind::Down,
        key,
        modifiers,
        chars: chars.to_string(),
    });
    app.tick();
}

fn approx_color(a: Color, b: Color) -> bool {
    (a.r - b.r).abs() < 0.005
        && (a.g - b.g).abs() < 0.005
        && (a.b - b.b).abs() < 0.005
        && (a.a - b.a).abs() < 0.005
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
                        "{context}: ICONS text {content:?} uses unpinned size {}",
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
        "{context}: exceeded 7 chrome atlas pages: {pages:?}"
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

fn sample_steps() -> Vec<StepItem> {
    vec![
        StepItem::new("Welcome", StepState::Completed),
        StepItem::new("Hardware", StepState::Completed),
        StepItem::new("Disks", StepState::Active),
        StepItem::new("Security", StepState::Warning),
        StepItem::new("Account", StepState::Pending),
        StepItem::new("Review & Install", StepState::Pending),
        StepItem::new("Complete", StepState::Locked),
    ]
}

const VALID_RECOVERY_CODE: &str = "7K3NP-9V2QR-4M8TX-5W6YH-2J9BD-8C4EF";

// ── 1. Token-Purity Guard & Full Wizard Budget (< 600 ops, <= 7 pages, 0 accent_fill) ──

#[test]
fn wizard_source_uses_strictly_semantic_tokens_with_zero_palette_or_hex() {
    let code_lines: String = include_str!("../src/wizard.rs")
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !code_lines.contains("palette::"),
        "wizard.rs must never reference palette::* directly"
    );
    assert!(
        !code_lines.contains("from_hex"),
        "wizard.rs must never use hardcoded hex colors"
    );
    assert!(
        !code_lines.contains("from_srgb8"),
        "wizard.rs must never use hardcoded sRGB colors"
    );
    assert!(
        !code_lines.contains("type_size::XXS"),
        "wizard.rs must never use 10 pt XXS chrome text"
    );
}

#[test]
fn full_wizard_chrome_obeys_ops_atlas_accent_and_light_dark_budgets() {
    let dirty = Arc::new(AtomicBool::new(true));
    let rail_st = StepRailState::with_dirty(2, dirty.clone());
    let hw_exp = Mutable::with_dirty(false, dirty.clone());
    let part_sel = Mutable::with_dirty(Some(0_usize), dirty.clone());
    let rec_st = RecoveryKeyCardState::with_dirty(dirty.clone());
    rec_st.set_revealed(true);

    let r_v = rail_st.clone();
    let h_v = hw_exp.clone();
    let p_v = part_sel.clone();
    let k_v = rec_st.clone();

    let view = Draw(move |ctx: &mut Ctx| {
        HeaderBar::new(1280.0)
            .app_mark(AppMark::new(phosphor::DOWNLOAD_SIMPLE, "Install Atrium"))
            .title("Install Atrium", false)
            .right_action(QuickAction::new("Power", phosphor::POWER, "Power", || {}))
            .render(ctx);

        StepRail::new(
            r_v.clone(),
            Rect::new(0.0, HEADER_BAR_H, STEP_RAIL_WIDTH, 602.0),
            sample_steps(),
        )
        .header("Setup")
        .render(ctx);

        // 7 HardwareCheckRows stacked on stage
        let hw_rows = [
            (phosphor::CPU, "Firmware & TPM", "UEFI · Tier M", HardwareStatus::Ready),
            (phosphor::MONITOR, "Display & GPU", "BootFb 1280×720", HardwareStatus::SafeMode),
            (phosphor::KEYBOARD, "HID Input", "1 kbd · 1 pointer", HardwareStatus::Ready),
            (phosphor::HARD_DRIVE, "Storage", "nda0 · 2.0 TiB NVMe", HardwareStatus::Ready),
            (phosphor::WIFI_HIGH, "Network", "Offline ready", HardwareStatus::NotFound),
            (phosphor::SPEAKER_HIGH, "Audio", "snd_hda · Lyra", HardwareStatus::Ready),
            (phosphor::BATTERY_HIGH, "Power", "AC connected", HardwareStatus::Ready),
        ];
        let mut y = HEADER_BAR_H + 12.0;
        for (idx, (ic, title, sum, st)) in hw_rows.into_iter().enumerate() {
            let mut row = HardwareCheckRow::new(ic, title, sum, st)
                .at(224.0, y)
                .width(500.0);
            if idx == 1 {
                row = row.expandable(
                    h_v.clone(),
                    vec![
                        "bootfb: EFI_FB 1280x720 32bpp".into(),
                        "native: atrium_gpu_amd (trial armed)".into(),
                    ],
                );
            }
            let h = row.height_px();
            row.render(ctx);
            y += h + 6.0;
        }

        // Before/After PartitionBar
        let mib = 1024_u64 * 1024;
        let gib = 1024_u64 * mib;
        let before = vec![
            PartitionSegment::new("ESP", 512 * mib, PartitionKind::EfiSystem),
            PartitionSegment::new("Windows", 500 * gib, PartitionKind::ExistingOs),
            PartitionSegment::new("Free", 500 * gib, PartitionKind::FreeSpace),
        ];
        let after = vec![
            PartitionSegment::new("ESP", 512 * mib, PartitionKind::EfiSystem),
            PartitionSegment::new("Windows", 500 * gib, PartitionKind::ExistingOs),
            PartitionSegment::new("Atrium Tessera", 500 * gib, PartitionKind::Tessera),
        ];
        PartitionBar::before_after(
            Rect::new(224.0, y + 6.0, 500.0, 0.0),
            "Before",
            before,
            "After",
            after,
        )
        .selected(p_v.clone())
        .render(ctx);

        // RecoveryKeyCard beside stage
        RecoveryKeyCard::new(
            k_v.clone(),
            Rect::new(744.0, HEADER_BAR_H + 12.0, 512.0, 0.0),
            VALID_RECOVERY_CODE,
        )
        .on_copy(|| {})
        .on_save_usb(|| {})
        .on_print(|| {})
        .render(ctx);

        StatusBar::new(Rect::new(0.0, 720.0 - STATUS_BAR_H, 1280.0, STATUS_BAR_H))
            .status_text("Safe Graphics · UEFI GOP 1280×720 · Offline ready")
            .right_text("US · Tier M")
            .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty);
    app.set_viewport(Size::new(1280.0, 720.0));

    for theme in [Semantic::LIGHT, Semantic::DARK] {
        app.set_theme(theme);
        app.tick();

        let ops = app.tree().len();
        assert!(
            ops < 600,
            "Full wizard chrome emitted {ops} ops in {:?} (budget < 600)",
            theme.mode
        );
        assert_atlas_budget(app.tree(), &format!("FullWizard {:?}", theme.mode));
        assert_eq!(
            count_accent_fill_nodes(app.tree(), theme),
            0,
            "All 4 wizard widgets must emit 0 accent_fill nodes in {:?}",
            theme.mode
        );
    }
}

// ── 2. StepRail: States, Locking, Click-to-Jump, Keyboard Nav & Stable NodeIds ──

#[test]
fn step_rail_navigation_locking_keyboard_and_stable_node_ids() {
    let dirty = Arc::new(AtomicBool::new(true));
    let active_m = Mutable::with_dirty(2_usize, dirty.clone());
    let state = StepRailState::from_mutable(active_m.clone());
    let selected_log: Rc<RefCell<Vec<usize>>> = Rc::new(RefCell::new(Vec::new()));

    let st_v = state.clone();
    let log_v = selected_log.clone();
    let view = Draw(move |ctx: &mut Ctx| {
        let l = log_v.clone();
        StepRail::new(
            st_v.clone(),
            Rect::new(0.0, 0.0, STEP_RAIL_COMPACT_WIDTH, 480.0),
            sample_steps(),
        )
        .on_select(move |idx| l.borrow_mut().push(idx))
        .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty.clone());
    app.set_viewport(Size::new(1024.0, 768.0));
    app.tick();

    assert_atlas_budget(app.tree(), "StepRail");
    assert_eq!(count_accent_fill_nodes(app.tree(), Semantic::LIGHT), 0);

    // Active step (index 2, "Disks") has 2 px accent_mark bar + bg_elevated fill.
    let t = Semantic::LIGHT;
    assert!(app.tree().iter().any(|(_, n)| matches!(
        n,
        Node::Rect { rect, fill, .. }
            if (rect.w() - 2.0).abs() < 0.1 && approx_color(*fill, t.accent_mark())
    )));
    assert!(app.tree().iter().any(|(_, n)| matches!(
        n,
        Node::Rect { rect, fill, .. }
            if (rect.h() - STEP_RAIL_ROW_H).abs() < 0.5 && approx_color(*fill, t.bg_elevated())
    )));
    // Completed shows CHECK_CIRCLE in success_fg; Warning shows WARNING in warning_fg.
    assert!(app.tree().iter().any(|(_, n)| matches!(
        n,
        Node::Text { content, style, .. }
            if *content == phosphor::CHECK_CIRCLE.to_string()
                && approx_color(style.color, t.success_fg())
    )));
    assert!(app.tree().iter().any(|(_, n)| matches!(
        n,
        Node::Text { content, style, .. }
            if *content == phosphor::WARNING.to_string()
                && approx_color(style.color, t.warning_fg())
    )));

    // Capture NodeIds before hover/click to verify invariance.
    let ids_before: Vec<NodeId> = app.tree().iter().map(|(id, _)| id).collect();

    // Hover "Welcome" (Completed, index 0) -> exact same NodeIds!
    let welcome_r = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == "Welcome" => Some(*rect),
            _ => None,
        })
        .expect("Welcome step label");
    hover(&mut app, welcome_r.x() + 5.0, welcome_r.y() + 5.0);
    let ids_hover: Vec<NodeId> = app.tree().iter().map(|(id, _)| id).collect();
    assert_eq!(ids_before, ids_hover, "StepRail NodeIds must stay invariant on hover");

    // Click "Welcome" (Completed) -> jumps active to 0 & trips dirty flag.
    dirty.store(false, Ordering::SeqCst);
    click(&mut app, welcome_r.x() + 5.0, welcome_r.y() + 5.0);
    assert_eq!(state.active(), 0);
    assert_eq!(active_m.get(), 0);
    assert_eq!(*selected_log.borrow(), vec![0]);

    // Click "Account" (Pending, index 4) -> ignored by default.
    let acct_r = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == "Account" => Some(*rect),
            _ => None,
        })
        .expect("Account step label");
    click(&mut app, acct_r.x() + 5.0, acct_r.y() + 5.0);
    assert_eq!(state.active(), 0, "Pending step must not jump when allow_pending_jump=false");

    // Click "Complete" (Locked, index 6) -> suppressed.
    let comp_r = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == "Complete" => Some(*rect),
            _ => None,
        })
        .expect("Complete step label");
    click(&mut app, comp_r.x() + 5.0, comp_r.y() + 5.0);
    assert_eq!(state.active(), 0, "Locked step must suppress click");

    // Keyboard navigation: focus the rail via Tab, then
    // Down -> 1 (Hardware), Down -> 2 (Disks), Down -> 3 (Security), Enter -> jumps to 3!
    key_down(&mut app, Key::Tab, "", Modifiers::default());
    key_down(&mut app, Key::Down, "", Modifiers::default());
    assert_eq!(state.highlighted.get(), Some(1));
    key_down(&mut app, Key::Down, "", Modifiers::default());
    assert_eq!(state.highlighted.get(), Some(2));
    key_down(&mut app, Key::Down, "", Modifiers::default());
    assert_eq!(state.highlighted.get(), Some(3));
    // One more Down skips Pending (4, 5) and Locked (6) and wraps back to 0!
    key_down(&mut app, Key::Down, "", Modifiers::default());
    assert_eq!(state.highlighted.get(), Some(0));
    // Up wraps back to 3 (Security).
    key_down(&mut app, Key::Up, "", Modifiers::default());
    assert_eq!(state.highlighted.get(), Some(3));
    // Enter activates step 3!
    key_down(&mut app, Key::Enter, "", Modifiers::default());
    assert_eq!(state.active(), 3);
    assert_eq!(*selected_log.borrow(), vec![0, 3]);

    // Lock entire rail (active install): clicking Completed "Welcome" must now be suppressed!
    dirty.store(false, Ordering::SeqCst);
    state.set_locked(true);
    assert!(dirty.load(Ordering::SeqCst), "set_locked must trip dirty flag");
    app.tick();

    let ids_locked: Vec<NodeId> = app.tree().iter().map(|(id, _)| id).collect();
    assert_eq!(ids_before, ids_locked, "StepRail NodeIds must stay invariant when locked");

    click(&mut app, welcome_r.x() + 5.0, welcome_r.y() + 5.0);
    assert_eq!(state.active(), 3, "Locked rail must suppress all clicks");
    assert_eq!(*selected_log.borrow(), vec![0, 3]);
}

// ── 3. HardwareCheckRow: 36 px, Status Contrast, Expand/Collapse & MONO Details ──

#[test]
fn hardware_check_row_status_contrast_expand_collapse_and_dirty_flag() {
    // Verify WCAG contrast >= 4.5:1 for Ready, SafeMode, Error status pills in Light & Dark.
    for theme in [Semantic::LIGHT, Semantic::DARK] {
        for status in [
            HardwareStatus::Ready,
            HardwareStatus::SafeMode,
            HardwareStatus::Error,
        ] {
            let ratio = status.fg(theme).contrast(status.pill_bg(theme));
            assert!(
                ratio >= 4.5,
                "HardwareStatus::{status:?} in {:?} contrast {ratio:.2}:1 must be >= 4.5:1",
                theme.mode
            );
        }
    }

    let dirty = Arc::new(AtomicBool::new(true));
    let expanded = Mutable::with_dirty(false, dirty.clone());
    let toggles = Arc::new(AtomicUsize::new(0));

    let exp_v = expanded.clone();
    let tog_v = toggles.clone();
    let view = Draw(move |ctx: &mut Ctx| {
        let t = tog_v.clone();
        HardwareCheckRow::new(
            phosphor::MONITOR,
            "Display & GPU",
            "atrium_bootfb 1280×720",
            HardwareStatus::SafeMode,
        )
        .at(20.0, 20.0)
        .width(560.0)
        .expandable(
            exp_v.clone(),
            vec![
                "PCI 0:3:0:0 AMD RDNA4 -> atrium_gpu_amd".into(),
                "Safe framebuffer active until first-boot trial".into(),
            ],
        )
        .on_toggle(move |_| {
            t.fetch_add(1, Ordering::Relaxed);
        })
        .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty.clone());
    app.set_viewport(Size::new(640.0, 300.0));
    app.tick();

    assert_atlas_budget(app.tree(), "HardwareCheckRow collapsed");
    assert_eq!(count_accent_fill_nodes(app.tree(), Semantic::LIGHT), 0);

    // Collapsed height is strictly 36 px and shows CARET_RIGHT.
    assert!(app.tree().iter().any(|(_, n)| matches!(
        n,
        Node::Rect { rect, .. }
            if (rect.w() - 560.0).abs() < 0.5 && (rect.h() - HARDWARE_ROW_H).abs() < 0.5
    )));
    assert!(app.tree().iter().any(|(_, n)| matches!(
        n,
        Node::Text { content, .. } if *content == phosphor::CARET_RIGHT.to_string()
    )));
    assert!(!app.tree().iter().any(|(_, n)| matches!(
        n,
        Node::Text { content, .. } if content.contains("AMD RDNA4")
    )));

    // Hover invariant NodeIds.
    let ids_before: Vec<NodeId> = app.tree().iter().map(|(id, _)| id).collect();
    hover(&mut app, 100.0, 38.0);
    let ids_hover: Vec<NodeId> = app.tree().iter().map(|(id, _)| id).collect();
    assert_eq!(ids_before, ids_hover, "HardwareCheckRow NodeIds must stay invariant on hover");

    // Click row to expand -> shows CARET_DOWN + MONO 13 pt detail lines.
    dirty.store(false, Ordering::SeqCst);
    click(&mut app, 100.0, 38.0);
    assert!(expanded.get());
    assert_eq!(toggles.load(Ordering::Relaxed), 1);
    assert_atlas_budget(app.tree(), "HardwareCheckRow expanded");
    assert_eq!(count_accent_fill_nodes(app.tree(), Semantic::LIGHT), 0);
    assert!(app.tree().iter().any(|(_, n)| matches!(
        n,
        Node::Text { content, .. } if *content == phosphor::CARET_DOWN.to_string()
    )));
    assert!(app.tree().iter().any(|(_, n)| matches!(
        n,
        Node::Text { content, style, .. }
            if content.contains("AMD RDNA4")
                && style.family == font::MONO
                && (style.size - type_size::SM).abs() < 0.1
    )));

    // Keyboard Left collapses; Right re-expands.
    key_down(&mut app, Key::Left, "", Modifiers::default());
    assert!(!expanded.get());
    key_down(&mut app, Key::Right, "", Modifiers::default());
    assert!(expanded.get());
    assert_eq!(toggles.load(Ordering::Relaxed), 3);
}

// ── 4. PartitionBar: 16 px ESP Sliver Clamp, < 40 Ops, Before/After & Drag Resize ──

#[test]
fn partition_bar_clamps_512_mib_esp_in_2_tib_disk_to_16_px_and_is_clickable() {
    let mib = 1024_u64 * 1024;
    let tib = 1024_u64 * 1024 * mib;
    let esp_bytes = 512 * mib;
    let tessera_bytes = 2 * tib - esp_bytes;

    let segs = vec![
        PartitionSegment::new("ESP", esp_bytes, PartitionKind::EfiSystem).detail("FAT32"),
        PartitionSegment::new("Atrium Tessera", tessera_bytes, PartitionKind::Tessera),
    ];

    // Pure math verification: 512 MiB / 2 TiB is ~0.024% (0.146 px raw), clamped strictly to 16 px!
    let ws = compute_segment_widths(&segs, 600.0, PARTITION_MIN_SLIVER_PX);
    assert_eq!(ws.len(), 2);
    assert!(
        (ws[0] - PARTITION_MIN_SLIVER_PX).abs() < 1e-3,
        "512 MiB ESP on 2 TiB disk must clamp to 16 px, got {}",
        ws[0]
    );
    assert!(
        (ws[0] + ws[1] - 600.0).abs() < 1e-2,
        "Widths must sum exactly to track width"
    );

    // Headless Pergola render + click test on the 16 px ESP sliver!
    let dirty = Arc::new(AtomicBool::new(true));
    let selected = Mutable::with_dirty(None, dirty.clone());
    let clicks = Rc::new(RefCell::new(Vec::new()));

    let sel_v = selected.clone();
    let clk_v = clicks.clone();
    let segs_v = segs.clone();
    let view = Draw(move |ctx: &mut Ctx| {
        let c = clk_v.clone();
        PartitionBar::new(Rect::new(20.0, 20.0, 602.0, PARTITION_BAR_H), segs_v.clone())
            .selected(sel_v.clone())
            .on_select(move |idx| c.borrow_mut().push(idx))
            .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty);
    app.set_viewport(Size::new(660.0, 120.0));
    app.tick();

    // Direct Node::Rects ONLY -> well under 40 ops!
    let ops = app.tree().len();
    assert!(
        ops < 40,
        "Single PartitionBar emitted {ops} ops (budget < 40)"
    );
    assert_atlas_budget(app.tree(), "PartitionBar single");
    assert_eq!(count_accent_fill_nodes(app.tree(), Semantic::LIGHT), 0);

    // Verify rendered ESP segment rect is at least 16 px wide and clickable!
    let esp_rect = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Rect { rect, fill, .. }
                if (rect.x() - 21.0).abs() < 0.5
                    && (rect.w() - PARTITION_MIN_SLIVER_PX).abs() < 0.5
                    && approx_color(*fill, PartitionKind::EfiSystem.border(Semantic::LIGHT)) =>
            {
                Some(*rect)
            }
            _ => None,
        })
        .expect("16 px ESP sliver rect");

    click(&mut app, esp_rect.x() + 8.0, esp_rect.y() + esp_rect.h() * 0.5);
    assert_eq!(selected.get(), Some(0));
    assert_eq!(*clicks.borrow(), vec![0]);

    // Click Tessera segment (index 1).
    click(&mut app, 320.0, 34.0);
    assert_eq!(selected.get(), Some(1));
    assert_eq!(*clicks.borrow(), vec![0, 1]);
}

#[test]
fn partition_bar_before_after_and_drag_resize_handle_sync_mutable_bytes() {
    let dirty = Arc::new(AtomicBool::new(true));
    let gib = 1024_u64 * 1024 * 1024;
    let mib = 1024_u64 * 1024;
    let total_os = 500 * gib;
    let win_size = Mutable::with_dirty(300 * gib, dirty.clone());
    let resize_events = Rc::new(RefCell::new(Vec::new()));

    let ws_v = win_size.clone();
    let re_v = resize_events.clone();
    let view = Draw(move |ctx: &mut Ctx| {
        let cur_win = ws_v.get();
        let atrium_sz = total_os.saturating_sub(cur_win);
        let before = vec![
            PartitionSegment::new("ESP", 512 * mib, PartitionKind::EfiSystem),
            PartitionSegment::new("Windows", total_os, PartitionKind::ExistingOs),
        ];
        let after = vec![
            PartitionSegment::new("ESP", 512 * mib, PartitionKind::EfiSystem),
            PartitionSegment::new("Windows", cur_win, PartitionKind::ExistingOs),
            PartitionSegment::new("Atrium", atrium_sz, PartitionKind::Tessera),
            PartitionSegment::new("Old", 16 * gib, PartitionKind::WillErase),
            PartitionSegment::new("BIOS", 512 * 1024, PartitionKind::BiosBoot),
        ];
        let re = re_v.clone();
        PartitionBar::before_after(
            Rect::new(20.0, 20.0, 600.0, 0.0),
            "Before (Current)",
            before,
            "After (Dual-Boot)",
            after,
        )
        .resize_handle(PartitionResizeConfig::new(
            1,
            ws_v.clone(),
            100 * gib,
            400 * gib,
            10 * gib,
        ))
        .on_resize(move |b| re.borrow_mut().push(b))
        .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty.clone());
    app.set_viewport(Size::new(680.0, 200.0));
    app.tick();

    assert_atlas_budget(app.tree(), "PartitionBar Before/After");
    assert_eq!(count_accent_fill_nodes(app.tree(), Semantic::LIGHT), 0);

    // Verify both Before and After labels render.
    assert!(app.tree().iter().any(|(_, n)| matches!(
        n,
        Node::Text { content, .. } if content == "Before (Current)"
    )));
    assert!(app.tree().iter().any(|(_, n)| matches!(
        n,
        Node::Text { content, .. } if content == "After (Dual-Boot)"
    )));

    // Find the 4 px accent_mark drag handle grip and drag it left to shrink Windows!
    let grip_rect = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Rect { rect, fill, .. }
                if (rect.w() - 4.0).abs() < 0.2
                    && (rect.h() - (PARTITION_BAR_H + 2.0)).abs() < 0.5
                    && approx_color(*fill, Semantic::LIGHT.accent_mark()) =>
            {
                Some(*rect)
            }
            _ => None,
        })
        .expect("PartitionBar drag-resize grip");

    let gx = grip_rect.x() + 2.0;
    let gy = grip_rect.y() + grip_rect.h() * 0.5;
    dirty.store(false, Ordering::SeqCst);
    app.handle_event(Event::PointerDown {
        at: Point::new(gx, gy),
    });
    app.handle_event(Event::PointerMove {
        at: Point::new(gx - 120.0, gy),
    });
    app.handle_event(Event::PointerUp {
        at: Point::new(gx - 120.0, gy),
    });
    app.tick();

    let after_drag = win_size.get();
    assert!(
        after_drag < 300 * gib && after_drag >= 100 * gib,
        "Dragging split handle left must shrink Windows within [100, 300) GiB, got {}",
        format_bytes_binary(after_drag)
    );
    assert_eq!(
        after_drag % (10 * gib),
        0,
        "Dragged size must snap to 10 GiB step"
    );
    assert!(
        !resize_events.borrow().is_empty(),
        "on_resize callback must fire on drag"
    );

    // Keyboard Right arrow nudges handle up by +10 GiB.
    let before_key = win_size.get();
    key_down(&mut app, Key::Right, "", Modifiers::default());
    assert_eq!(win_size.get(), before_key + 10 * gib);
}

// ── 5. RecoveryKeyCard: Reveal/Mask, Checksum Badge, Actions & Confirmation Gates ──

#[test]
fn recovery_key_card_reveal_mask_checksum_actions_and_checkbox_gate() {
    let dirty = Arc::new(AtomicBool::new(true));
    let state = RecoveryKeyCardState::with_dirty(dirty.clone());
    let copy_cnt = Arc::new(AtomicUsize::new(0));
    let usb_cnt = Arc::new(AtomicUsize::new(0));
    let print_cnt = Arc::new(AtomicUsize::new(0));
    let checksum_ok = Mutable::with_dirty(true, dirty.clone());

    let st_v = state.clone();
    let cc_v = copy_cnt.clone();
    let uc_v = usb_cnt.clone();
    let pc_v = print_cnt.clone();
    let ck_v = checksum_ok.clone();

    let view = Draw(move |ctx: &mut Ctx| {
        let cc = cc_v.clone();
        let uc = uc_v.clone();
        let pc = pc_v.clone();
        RecoveryKeyCard::new(
            st_v.clone(),
            Rect::new(20.0, 20.0, 540.0, 0.0),
            VALID_RECOVERY_CODE,
        )
        .checksum_valid(ck_v.get())
        .on_copy(move || {
            cc.fetch_add(1, Ordering::Relaxed);
        })
        .on_save_usb(move || {
            uc.fetch_add(1, Ordering::Relaxed);
        })
        .on_print(move || {
            pc.fetch_add(1, Ordering::Relaxed);
        })
        .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty.clone());
    app.set_viewport(Size::new(640.0, 320.0));
    app.tick();

    assert_atlas_budget(app.tree(), "RecoveryKeyCard masked");
    assert_eq!(count_accent_fill_nodes(app.tree(), Semantic::LIGHT), 0);

    // Masked by default: shows "•••••" and NOT the plaintext groups.
    assert!(app.tree().iter().any(|(_, n)| matches!(
        n,
        Node::Text { content, style, .. }
            if content == "•••••"
                && style.family == font::MONO
                && (style.size - type_size::SM).abs() < 0.1
                && style.weight == Weight::Semibold
    )));
    assert!(!app.tree().iter().any(|(_, n)| matches!(
        n,
        Node::Text { content, .. } if content == "7K3NP"
    )));
    // Checksum valid badge shows SEAL_CHECK in success_fg.
    assert!(app.tree().iter().any(|(_, n)| matches!(
        n,
        Node::Text { content, style, .. }
            if *content == phosphor::SEAL_CHECK.to_string()
                && approx_color(style.color, Semantic::LIGHT.success_fg())
    )));

    // Click "Reveal" -> reveals 6x5 Crockford groups in MONO 13 pt Semibold.
    let rev_r = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == "Reveal" => Some(*rect),
            _ => None,
        })
        .expect("Reveal button text");
    dirty.store(false, Ordering::SeqCst);
    click(&mut app, rev_r.x() + rev_r.w() * 0.5, rev_r.y() + rev_r.h() * 0.5);
    assert!(state.is_revealed());
    assert_atlas_budget(app.tree(), "RecoveryKeyCard revealed");
    assert_eq!(count_accent_fill_nodes(app.tree(), Semantic::LIGHT), 0);
    for grp in ["7K3NP", "9V2QR", "4M8TX", "5W6YH", "2J9BD", "8C4EF"] {
        assert!(
            app.tree().iter().any(|(_, n)| matches!(
                n,
                Node::Text { content, style, .. }
                    if content == grp
                        && style.family == font::MONO
                        && (style.size - type_size::SM).abs() < 0.1
                        && style.weight == Weight::Semibold
            )),
            "Expected revealed MONO 13 pt Semibold group {grp}"
        );
    }

    // Action callbacks: Copy, Save to USB, Print.
    for (lbl, counter) in [
        ("Copy", &copy_cnt),
        ("Save to USB", &usb_cnt),
        ("Print", &print_cnt),
    ] {
        let r = app
            .tree()
            .iter()
            .find_map(|(_, n)| match n {
                Node::Text { content, rect, .. } if content == lbl => Some(*rect),
                _ => None,
            })
            .unwrap_or_else(|| panic!("Action button {lbl}"));
        click(&mut app, r.x() + r.w() * 0.5, r.y() + r.h() * 0.5);
        assert_eq!(counter.load(Ordering::Relaxed), 1, "{lbl} callback must fire");
    }

    // Confirmation checkbox gate.
    assert!(!state.is_confirmed(VALID_RECOVERY_CODE, RecoveryConfirmMode::Checkbox));
    let cb_r = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == "I have saved my recovery key" => {
                Some(*rect)
            }
            _ => None,
        })
        .expect("Confirmation checkbox label");
    click(&mut app, cb_r.x() + 10.0, cb_r.y() + cb_r.h() * 0.5);
    assert_eq!(state.acknowledged.get(), Check::On);
    assert!(state.is_confirmed(VALID_RECOVERY_CODE, RecoveryConfirmMode::Checkbox));

    // Invalid checksum switches badge to WARNING in danger_fg and blocks is_confirmed().
    checksum_ok.set(false);
    app.tick();
    assert!(app.tree().iter().any(|(_, n)| matches!(
        n,
        Node::Text { content, style, .. }
            if *content == phosphor::WARNING.to_string()
                && approx_color(style.color, Semantic::LIGHT.danger_fg())
    )));
    let card_invalid = RecoveryKeyCard::new(
        state.clone(),
        Rect::new(0.0, 0.0, 540.0, 0.0),
        VALID_RECOVERY_CODE,
    )
    .checksum_valid(false);
    assert!(
        !card_invalid.is_confirmed(),
        "Invalid checksum must block RecoveryKeyCard::is_confirmed()"
    );
}

#[test]
fn recovery_key_card_group_verify_gate_and_narrow_2x3_layout() {
    let dirty = Arc::new(AtomicBool::new(true));
    let state = RecoveryKeyCardState::with_dirty(dirty.clone());
    state.set_revealed(true);
    let mode = RecoveryConfirmMode::VerifyGroup { group_index: 3 }; // Group 4 = "5W6YH"

    let st_v = state.clone();
    let view = Draw(move |ctx: &mut Ctx| {
        RecoveryKeyCard::new(
            st_v.clone(),
            Rect::new(16.0, 16.0, 360.0, 0.0),
            VALID_RECOVERY_CODE,
        )
        .confirm_mode(mode)
        .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty.clone());
    app.set_viewport(Size::new(420.0, 360.0));
    app.set_theme(Semantic::DARK);
    app.tick();

    assert_atlas_budget(app.tree(), "RecoveryKeyCard VerifyGroup Dark 2x3");
    assert_eq!(count_accent_fill_nodes(app.tree(), Semantic::DARK), 0);
    assert!(!state.is_confirmed(VALID_RECOVERY_CODE, mode));

    // Wrong 5-char group stays unconfirmed.
    state.verify_input.set(TextEdit::new("AAAAA"));
    app.tick();
    assert!(!state.is_confirmed(VALID_RECOVERY_CODE, mode));

    // Matching group (lowercase + spaces tolerated) confirms cleanly!
    dirty.store(false, Ordering::SeqCst);
    state.verify_input.set(TextEdit::new(" 5w6yh "));
    assert!(dirty.load(Ordering::SeqCst), "verify_input must trip dirty flag");
    app.tick();
    assert!(state.is_confirmed(VALID_RECOVERY_CODE, mode));
    assert_eq!(count_accent_fill_nodes(app.tree(), Semantic::DARK), 0);
    assert!(app.tree().iter().any(|(_, n)| matches!(
        n,
        Node::Text { content, style, .. }
            if *content == phosphor::CHECK_CIRCLE.to_string()
                && approx_color(style.color, Semantic::DARK.success_fg())
    )));

    // Crockford ambiguity tolerance: O -> 0, I/L -> 1.
    assert_eq!(normalize_crockford("o1-il "), "0111");
    assert!(!is_valid_crockford_6x5("TOO-SHORT"));
}
