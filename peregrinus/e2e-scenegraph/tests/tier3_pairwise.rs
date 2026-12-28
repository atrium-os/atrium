//! Tier 3 — Cross-Feature Pairwise Combinations (12 opaque-box tests: `t3_01`..`t3_12`).
//!
//! Aligned 1:1 with `TEST_INFRA.md` §2 and `e2e_spec_miner_r1_1/handoff.md`.

#![forbid(unsafe_code)]

use std::time::{Duration, Instant};

use forum_ctl::ToStatus;
use fresco_protocol::{
    focus_cause as fresco_focus_cause, popup_align, popup_dismiss, popup_side, AppearancePayload,
    FillPaint as FrescoFillPaint, PopupDismissedEvent, PopupPlacedEvent, WindowFocusChangedEvent,
    APPEARANCE_DARK, APPEARANCE_LIGHT,
};
use peregrinus_bridge::{ForumMenuClient, SliceGuestMemory, MAX_V2_NODES_PER_WINDOW};
use peregrinus_e2e_scenegraph::guest::{
    assert_zero_forbidden_win_blue, base_manifest_toml, decode_host_messages, make_solid_slot_blob,
    parse_manifest_appearance, send_frame_step, spawn_bridge, spawn_bridge_with_forum_menu,
    StreamBridgeSession,
};
use peregrinus_e2e_scenegraph::mock_forum_status::{MockForumStatusMode, MockForumStatusServer};
use peregrinus_e2e_scenegraph::mock_frescod::{DecodedFrescoOp, MockFrescodConfig};
use peregrinus_e2e_scenegraph::tokens::{
    approx_rgba, font_alias, metrics, radius, srgb8_to_srgb_f32, token,
};
use peregrinus_wire::{
    appearance_scheme, fill_rule, fill_verb, focus_cause, group_flags, AppMenuItem, AppMenuMessage,
    AppMenuPicked, AppMenuSection, Appearance, FillPaint, FontOpen, FrameBegin, GradientStop,
    GuestMessage, HostMessage, InputEvent, PopupEvent, PopupOpen, SceneOp, TextMeasure,
    FEATURE_APP_MENU, FEATURE_SCENE_V2, MAX_APP_MENU_ITEMS, MAX_APP_MENU_SECTIONS,
};

#[test]
fn t3_01_fa1_x_fa2_mixed_solid_gradient_rect_text_color_space_split_in_one_frame() {
    let (mock, mut bridge) = spawn_bridge("t3-01", MockFrescodConfig::default()).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();
    bridge
        .handle_guest_message(
            GuestMessage::FontOpen(FontOpen {
                req_id: 1,
                name: font_alias::SANS.to_string(),
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("FONT_OPEN");
    let fid = decode_host_messages(&out)
        .unwrap()
        .into_iter()
        .find_map(|m| match m {
            HostMessage::FontReply(r) => Some(r.font_id),
            _ => None,
        })
        .unwrap();
    out.clear();

    let stop0 = [0x80, 0x80, 0x80, 0xFF];
    let stop1 = [0xFF, 0xFF, 0xFF, 0xFF];

    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        640,
        480,
        FEATURE_SCENE_V2,
        &[],
        &[
            SceneOp::NodeSetRectRounded {
                node_id: 1,
                z: 0,
                x: 10.0,
                y: 10.0,
                w: 120.0,
                h: 32.0,
                radius: radius::SM,
                rgba: token("accent_fill").light_srgb,
            },
            SceneOp::NodeSetFill {
                node_id: 2,
                rule: fill_rule::NONZERO,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                opacity: 1.0,
                clip: None,
                paint: FillPaint::Solid {
                    rgba: token("bg_canvas").light_srgb,
                },
                verbs: vec![fill_verb::MOVE, fill_verb::LINE, fill_verb::LINE, fill_verb::CLOSE],
                points: vec![[0.0, 0.0], [100.0, 0.0], [100.0, 40.0]],
            },
            SceneOp::NodeSetFill {
                node_id: 3,
                rule: fill_rule::NONZERO,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 50.0],
                opacity: 1.0,
                clip: None,
                paint: FillPaint::Linear {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 100.0,
                    y1: 0.0,
                    stops: vec![
                        GradientStop { offset: 0.0, rgba: stop0 },
                        GradientStop { offset: 1.0, rgba: stop1 },
                    ],
                },
                verbs: vec![fill_verb::MOVE, fill_verb::LINE, fill_verb::LINE, fill_verb::CLOSE],
                points: vec![[0.0, 0.0], [100.0, 0.0], [100.0, 40.0]],
            },
            SceneOp::NodeSetTextRun {
                node_id: 4,
                font_id: fid,
                size_px: 15.0,
                weight: 400,
                x: 20.0,
                y: 18.0,
                rgba: token("text_primary").light_srgb,
                text: "Split".into(),
            },
        ],
        &mut out,
    )
    .expect("mixed solid+gradient+text frame must succeed");

    let ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert!(ops.iter().any(|o| match &o.decoded {
        DecodedFrescoOp::SceneNodeRect { node_id: 1, params } => {
            approx_rgba([params.r, params.g, params.b, params.a], token("accent_fill").light_linear(), 1e-4)
        }
        _ => false,
    }));
    assert!(ops.iter().any(|o| match &o.decoded {
        DecodedFrescoOp::SceneNodeFill { node_id: 2, params } => match params.paint {
            FrescoFillPaint::Solid { r, g, b, a } => {
                approx_rgba([r, g, b, a], token("bg_canvas").light_linear(), 1e-4)
            }
            _ => false,
        },
        _ => false,
    }));
    assert!(ops.iter().any(|o| match &o.decoded {
        DecodedFrescoOp::SceneNodeFill { node_id: 3, params } => match &params.paint {
            FrescoFillPaint::Linear { stops, .. } if stops.len() == 2 => {
                approx_rgba([stops[0].r, stops[0].g, stops[0].b, stops[0].a], srgb8_to_srgb_f32(stop0), 1e-4)
            }
            _ => false,
        },
        _ => false,
    }));
    assert!(ops.iter().any(|o| match &o.decoded {
        DecodedFrescoOp::TextRunInstall(tr) if tr.node_id == 4 => {
            approx_rgba([tr.r, tr.g, tr.b, tr.a], token("text_primary").light_linear(), 1e-4)
        }
        _ => false,
    }));
}

#[test]
fn t3_02_fa2_x_fa5_live_light_to_dark_switch_recolorizes_controls_and_text() {
    let (mock, mut bridge) = spawn_bridge("t3-02", MockFrescodConfig::default()).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();
    bridge
        .handle_guest_message(
            GuestMessage::FontOpen(FontOpen {
                req_id: 1,
                name: font_alias::SANS.to_string(),
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("FONT_OPEN");
    let fid = decode_host_messages(&out)
        .unwrap()
        .into_iter()
        .find_map(|m| match m {
            HostMessage::FontReply(r) => Some(r.font_id),
            _ => None,
        })
        .unwrap();
    let _ = bridge.ensure_window(1, 480, 320).unwrap();

    // Inject live Light -> Dark transition.
    out.clear();
    mock.inject_appearance(AppearancePayload {
        scheme: APPEARANCE_DARK,
        high_contrast: false,
        accent: 0,
        text_size_milli: 1000,
    });
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        let _ = bridge.poll_fresco_events(&mut out, Instant::now());
        if decode_host_messages(&out)
            .unwrap()
            .iter()
            .any(|m| matches!(m, HostMessage::Appearance(a) if a.scheme == appearance_scheme::DARK))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(decode_host_messages(&out)
        .unwrap()
        .iter()
        .any(|m| matches!(m, HostMessage::Appearance(a) if a.scheme == appearance_scheme::DARK)));

    // Re-render in Dark mode: canvas #12161A, text #FAFBFC, accent-fg #D69E5C, accent-fill stays #9E6628.
    mock.clear_ops();
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        480,
        320,
        FEATURE_SCENE_V2,
        &[],
        &[
            SceneOp::NodeSetRectRounded {
                node_id: 1,
                z: 0,
                x: 0.0,
                y: 0.0,
                w: 480.0,
                h: 320.0,
                radius: 0.0,
                rgba: token("bg_canvas").dark_srgb,
            },
            SceneOp::NodeSetRectRounded {
                node_id: 2,
                z: 1,
                x: 360.0,
                y: 264.0,
                w: 96.0,
                h: 32.0,
                radius: radius::SM,
                rgba: token("accent_fill").dark_srgb,
            },
            SceneOp::NodeSetTextRun {
                node_id: 3,
                font_id: fid,
                size_px: 15.0,
                weight: 400,
                x: 24.0,
                y: 24.0,
                rgba: token("text_primary").dark_srgb,
                text: "Dark Mode".into(),
            },
            SceneOp::NodeSetTextRun {
                node_id: 4,
                font_id: fid,
                size_px: 13.0,
                weight: 500,
                x: 24.0,
                y: 56.0,
                rgba: token("accent_fg").dark_srgb,
                text: "Learn more".into(),
            },
        ],
        &mut out,
    )
    .expect("dark mode frame must succeed");

    let ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert_zero_forbidden_win_blue(&ops);
    assert!(ops.iter().any(|o| match &o.decoded {
        DecodedFrescoOp::SceneNodeRect { node_id: 1, params } => {
            approx_rgba([params.r, params.g, params.b, params.a], token("bg_canvas").dark_linear(), 1e-4)
        }
        _ => false,
    }));
    assert!(ops.iter().any(|o| match &o.decoded {
        DecodedFrescoOp::SceneNodeRect { node_id: 2, params } => {
            approx_rgba([params.r, params.g, params.b, params.a], token("accent_fill").light_linear(), 1e-4)
        }
        _ => false,
    }));
    assert!(ops.iter().any(|o| match &o.decoded {
        DecodedFrescoOp::TextRunInstall(tr) if tr.node_id == 4 => {
            approx_rgba([tr.r, tr.g, tr.b, tr.a], token("accent_fg").dark_linear(), 1e-4)
        }
        _ => false,
    }));
}

#[test]
fn t3_03_fa3_x_fa4_popup_menu_measures_labels_via_text_measure_before_open() {
    let (mock, mut bridge) = spawn_bridge("t3-03", MockFrescodConfig::default()).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();
    let parent_fwin = bridge.ensure_window(1, 640, 480).unwrap();

    bridge
        .handle_guest_message(
            GuestMessage::FontOpen(FontOpen {
                req_id: 1,
                name: font_alias::SANS.to_string(),
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("FONT_OPEN");
    let fid = decode_host_messages(&out)
        .unwrap()
        .into_iter()
        .find_map(|m| match m {
            HostMessage::FontReply(r) => Some(r.font_id),
            _ => None,
        })
        .unwrap();

    let labels = ["Open", "Extract Here", "Extract to Folder...", "Properties"];
    let mut max_w = 0.0f32;
    for (i, label) in labels.iter().enumerate() {
        out.clear();
        bridge
            .handle_guest_message(
                GuestMessage::TextMeasure(TextMeasure {
                    req_id: (10 + i) as u32,
                    font_id: fid,
                    size_px: 13.0,
                    weight: 400,
                    text: (*label).to_string(),
                }),
                &mem,
                Some(&mut out),
                Instant::now(),
            )
            .expect("TEXT_MEASURE");
        let w = decode_host_messages(&out)
            .unwrap()
            .into_iter()
            .find_map(|m| match m {
                HostMessage::TextMeasureReply(r) => Some(r.width_px),
                _ => None,
            })
            .unwrap();
        if w > max_w {
            max_w = w;
        }
    }
    let popup_w = (max_w.ceil() as u32) + 40;
    let popup_h = (labels.len() as u32) * (metrics::MENU_ITEM_HEIGHT as u32) + 8;

    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 20,
                parent_window: 1,
                anchor: [100.0, 80.0, 0.0, 0.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: popup_w,
                height: popup_h,
                grab: true,
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("POPUP_OPEN with measured width");

    let popup_fwin = bridge.fresco_window_id(20).unwrap();
    mock.clear_ops();

    // Render labels into popup 20, then update parent window 1.
    let popup_ops: Vec<SceneOp> = labels
        .iter()
        .enumerate()
        .map(|(i, l)| SceneOp::NodeSetTextRun {
            node_id: 100 + i as u32,
            font_id: fid,
            size_px: 13.0,
            weight: 400,
            x: 20.0,
            y: 4.0 + (i as f32) * metrics::MENU_ITEM_HEIGHT,
            rgba: token("text_primary").light_srgb,
            text: (*l).to_string(),
        })
        .collect();
    send_frame_step(
        &mut bridge,
        20,
        1,
        1,
        popup_w,
        popup_h,
        FEATURE_SCENE_V2,
        &[],
        &popup_ops,
        &mut out,
    )
    .expect("popup text runs must succeed");

    send_frame_step(
        &mut bridge,
        1,
        1,
        2,
        640,
        480,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetRectRounded {
            node_id: 1,
            z: 0,
            x: 0.0,
            y: 0.0,
            w: 640.0,
            h: 480.0,
            radius: 0.0,
            rgba: token("bg_canvas").light_srgb,
        }],
        &mut out,
    )
    .expect("parent frame must still target parent window");

    let ops = mock.wait_for_frame_end(2, Duration::from_secs(1));
    assert_eq!(
        ops.iter()
            .filter(|o| o.target_window_id == popup_fwin
                && matches!(o.decoded, DecodedFrescoOp::TextRunInstall(_)))
            .count(),
        labels.len()
    );
    assert!(ops.iter().any(|o| o.target_window_id == parent_fwin
        && matches!(o.decoded, DecodedFrescoOp::SceneNodeRect { ref params, .. } if (params.w - 640.0).abs() < 1e-4)));
}

#[test]
fn t3_04_fa4_x_fa7_popup_opened_with_keyboard_vs_pointer_focus_cause() {
    let (mock, mut bridge) = spawn_bridge("t3-04", MockFrescodConfig::default()).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();
    let fwin = bridge.ensure_window(1, 640, 480).unwrap();

    // Open popup via keyboard focus -> verify Focus(KEYBOARD) + popup selection-bg + dismiss + reopen via pointer.
    mock.inject_focus_changed(WindowFocusChangedEvent {
        window_id: fwin,
        gained: true,
        cause: fresco_focus_cause::KEYBOARD,
    });
    let deadline = Instant::now() + Duration::from_millis(400);
    while Instant::now() < deadline {
        let _ = bridge.poll_fresco_events(&mut out, Instant::now());
        if !out.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(decode_host_messages(&out).unwrap().iter().any(|m| matches!(
        m,
        HostMessage::Input(InputEvent::Focus {
            cause: focus_cause::KEYBOARD,
            ..
        })
    )));

    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 30,
                parent_window: 1,
                anchor: [16.0, 28.0, 48.0, 24.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 180,
                height: 92,
                grab: true,
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("keyboard-opened popup");
    let pfwin = bridge.fresco_window_id(30).unwrap();

    // First item highlighted with selection-bg.
    send_frame_step(
        &mut bridge,
        30,
        1,
        1,
        180,
        92,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetRectRounded {
            node_id: 1,
            z: 1,
            x: 4.0,
            y: 4.0,
            w: 172.0,
            h: metrics::MENU_ITEM_HEIGHT,
            radius: radius::XS,
            rgba: token("selection_bg").light_srgb,
        }],
        &mut out,
    )
    .expect("keyboard popup highlight");

    // Dismiss and close.
    out.clear();
    mock.inject_popup_dismissed(PopupDismissedEvent {
        window_id: pfwin,
        reason: popup_dismiss::FOCUS,
    });
    let deadline = Instant::now() + Duration::from_millis(400);
    while Instant::now() < deadline {
        let _ = bridge.poll_fresco_events(&mut out, Instant::now());
        if decode_host_messages(&out)
            .unwrap()
            .iter()
            .any(|m| matches!(m, HostMessage::PopupEvent(PopupEvent::Dismissed { .. })))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    bridge
        .handle_guest_message(
            GuestMessage::PopupClose { popup_id: 30 },
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("POPUP_CLOSE");

    // Reopen on pointer focus -> zero selection-bg initial item.
    out.clear();
    mock.clear_ops();
    mock.inject_focus_changed(WindowFocusChangedEvent {
        window_id: fwin,
        gained: true,
        cause: fresco_focus_cause::POINTER,
    });
    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 31,
                parent_window: 1,
                anchor: [16.0, 28.0, 48.0, 24.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 180,
                height: 92,
                grab: true,
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("pointer-opened popup");
    send_frame_step(
        &mut bridge,
        31,
        1,
        1,
        180,
        92,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetRectRounded {
            node_id: 1,
            z: 0,
            x: 0.0,
            y: 0.0,
            w: 180.0,
            h: 92.0,
            radius: radius::MD,
            rgba: token("bg_elevated").light_srgb,
        }],
        &mut out,
    )
    .expect("pointer popup bg");
    let ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert!(!ops.iter().any(|o| match &o.decoded {
        DecodedFrescoOp::SceneNodeRect { params, .. } => {
            approx_rgba([params.r, params.g, params.b, params.a], token("selection_bg").light_linear(), 2e-3)
        }
        _ => false,
    }));
}

#[test]
fn t3_05_fa5_x_fa6_forum_status_availability_in_initial_and_live_appearance_and_disconnect() {
    let status = MockForumStatusServer::spawn(MockForumStatusMode::Normal).unwrap();
    let client = ForumMenuClient::try_connect_path(status.path()).expect("connect forum-status");
    let (mock, bridge) =
        spawn_bridge_with_forum_menu("t3-05", MockFrescodConfig::default(), client).unwrap();

    let mut sess = StreamBridgeSession::start(bridge, 1, 1).unwrap();
    let init = sess.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Appearance(_)))
    });
    assert!(init.iter().any(|m| matches!(
        m,
        HostMessage::Appearance(a) if (a.host_features & FEATURE_APP_MENU) != 0
    )));

    // Live Dark switch preserves FEATURE_APP_MENU while socket is alive.
    mock.inject_appearance(AppearancePayload {
        scheme: APPEARANCE_DARK,
        high_contrast: false,
        accent: 0,
        text_size_milli: 1000,
    });
    let dark = sess.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| {
            matches!(
                m,
                HostMessage::Appearance(a) if a.scheme == appearance_scheme::DARK
            )
        })
    });
    assert!(dark.iter().any(|m| matches!(
        m,
        HostMessage::Appearance(a)
            if a.scheme == appearance_scheme::DARK && (a.host_features & FEATURE_APP_MENU) != 0
    )));

    // Ensure forum-status server accepted the stream before disconnecting, then kill
    // forum-status.sock -> next appearance update clears FEATURE_APP_MENU!
    assert!(
        status.wait_for_connections(1, Duration::from_secs(1)) >= 1,
        "forum-status server must accept client connection before force_disconnect"
    );
    status.force_disconnect();
    std::thread::sleep(Duration::from_millis(50));
    let _ = sess.send(&GuestMessage::AppMenu(AppMenuMessage {
        window: 1,
        app_name: "App".into(),
        sections: vec![],
    }));
    std::thread::sleep(Duration::from_millis(50));

    mock.inject_appearance(AppearancePayload {
        scheme: APPEARANCE_LIGHT,
        high_contrast: false,
        accent: 0,
        text_size_milli: 1000,
    });
    let after = sess.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| {
            matches!(
                m,
                HostMessage::Appearance(a) if a.scheme == appearance_scheme::LIGHT
            )
        })
    });
    assert!(after.iter().any(|m| matches!(
        m,
        HostMessage::Appearance(a)
            if a.scheme == appearance_scheme::LIGHT && (a.host_features & FEATURE_APP_MENU) == 0
    )));
    let _ = sess.finish();
}

/// Whether each `Appearance` in `ms` offers the bar's menus.
fn offers_menu(ms: &[HostMessage]) -> Vec<bool> {
    ms.iter()
        .filter_map(|m| match m {
            HostMessage::Appearance(a) => Some((a.host_features & FEATURE_APP_MENU) != 0),
            _ => None,
        })
        .collect()
}

#[test]
fn t3_05b_a_lifted_menu_is_back_in_the_bar_after_forum_wm_starts_again() {
    let status = MockForumStatusServer::spawn(MockForumStatusMode::Normal).unwrap();
    let client = ForumMenuClient::try_connect_path(status.path()).expect("connect forum-status");
    let (_mock, bridge) =
        spawn_bridge_with_forum_menu("t3-05b", MockFrescodConfig::default(), client).unwrap();
    let mut sess = StreamBridgeSession::start(bridge, 1, 1).unwrap();
    let first = sess.read_until(Duration::from_secs(1), |ms| !offers_menu(ms).is_empty());
    assert_eq!(offers_menu(&first), [true]);
    sess.send(&GuestMessage::Begin(FrameBegin {
        window: 1,
        epoch: 1,
        base: 0,
        version: 1,
        width: 640,
        height: 480,
        features: FEATURE_SCENE_V2 | FEATURE_APP_MENU,
    }))
    .unwrap();
    sess.send(&GuestMessage::End { version: 1 }).unwrap();
    sess.send(&GuestMessage::AppMenu(AppMenuMessage {
        window: 1,
        app_name: "7zFM".into(),
        sections: vec![AppMenuSection {
            title: "File".into(),
            items: vec![AppMenuItem::Action { label: "Open".into(), enabled: true }],
        }],
    }))
    .unwrap();
    assert_eq!(status.wait_for_recorded(1, Duration::from_secs(1)).len(), 1);

    status.force_disconnect();
    let lost = sess.read_until(Duration::from_secs(1), |ms| !offers_menu(ms).is_empty());
    assert_eq!(offers_menu(&lost), [false], "the program draws its own menu meanwhile");
    let back = sess.read_until(Duration::from_secs(4), |ms| !offers_menu(ms).is_empty());
    assert_eq!(offers_menu(&back), [true]);
    let recorded = status.wait_for_recorded(2, Duration::from_secs(1));
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0], recorded[1], "the same menus, though the program sent them once");
    status.inject_picked(0, 0);
    let picked = sess.read_until(Duration::from_secs(1), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::AppMenuPicked(_)))
    });
    assert!(picked.iter().any(|m| matches!(m, HostMessage::AppMenuPicked(p) if p.window == 1)));

    // A denial stands.
    status.inject_denied("no");
    let denied = sess.read_until(Duration::from_secs(1), |ms| !offers_menu(ms).is_empty());
    assert_eq!(offers_menu(&denied), [false]);
    let connections = status.connection_count();
    let after = sess.read_until(Duration::from_millis(1500), |ms| !offers_menu(ms).is_empty());
    assert!(offers_menu(&after).is_empty());
    assert_eq!(status.connection_count(), connections);
    let _ = sess.finish();
}

#[test]
fn t3_06_fa6_x_fa4_lifted_app_menu_and_right_click_context_popup_coexist() {
    let status = MockForumStatusServer::spawn(MockForumStatusMode::Normal).unwrap();
    let client = ForumMenuClient::try_connect_path(status.path()).expect("connect forum-status");
    let (mock, bridge) =
        spawn_bridge_with_forum_menu("t3-06", MockFrescodConfig::default(), client).unwrap();

    let mut sess = StreamBridgeSession::start(bridge, 1, 1).unwrap();
    let _ = sess.read_until(Duration::from_millis(400), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Appearance(_)))
    });

    // Ensure window 1 exists via initial frame.
    sess.send(&GuestMessage::Begin(FrameBegin {
        window: 1,
        epoch: 1,
        base: 0,
        version: 1,
        width: 640,
        height: 480,
        features: FEATURE_SCENE_V2 | FEATURE_APP_MENU,
    }))
    .unwrap();
    sess.send(&GuestMessage::End { version: 1 }).unwrap();
    let _ = sess.read_until(Duration::from_millis(400), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Ack(_)))
    });

    // Lift top-level menu AND open pointer-anchored context popup concurrently.
    sess.send(&GuestMessage::AppMenu(AppMenuMessage {
        window: 1,
        app_name: "7zFM".into(),
        sections: vec![AppMenuSection {
            title: "File".into(),
            items: vec![AppMenuItem::Action {
                label: "Open".into(),
                enabled: true,
            }],
        }],
    }))
    .unwrap();
    sess.send(&GuestMessage::PopupOpen(PopupOpen {
        popup_id: 9,
        parent_window: 1,
        anchor: [100.0, 100.0, 0.0, 0.0],
        side: popup_side::BELOW,
        align: popup_align::START,
        width: 160,
        height: 112,
        grab: true,
    }))
    .unwrap();

    let recorded_status = status.wait_for_recorded(1, Duration::from_secs(1));
    assert!(matches!(recorded_status.first(), Some(ToStatus::SetAppMenu { .. })));

    let ops = mock.wait_until(Duration::from_secs(1), |ops| {
        ops.iter().any(|o| matches!(o.decoded, DecodedFrescoOp::PopupCreate { .. }))
    });
    let popup_fwin = ops
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::PopupCreate { assigned_id, .. } => Some(*assigned_id),
            _ => None,
        })
        .expect("expected OP_POPUP_CREATE");

    mock.inject_popup_placed(PopupPlacedEvent {
        window_id: popup_fwin,
        x: 100.0,
        y: 100.0,
        width: 160.0,
        height: 112.0,
        side: popup_side::BELOW,
    });
    status.inject_picked(0, 0);

    let events = sess.read_until(Duration::from_millis(600), |ms| {
        ms.iter()
            .any(|m| matches!(m, HostMessage::PopupEvent(PopupEvent::Placed { popup_id: 9, .. })))
            && ms.iter().any(|m| {
                matches!(
                    m,
                    HostMessage::AppMenuPicked(AppMenuPicked { menu: 0, index: 0, .. })
                )
            })
    });
    assert!(events
        .iter()
        .any(|m| matches!(m, HostMessage::PopupEvent(PopupEvent::Placed { popup_id: 9, .. }))));
    assert!(events.iter().any(|m| matches!(
        m,
        HostMessage::AppMenuPicked(AppMenuPicked { menu: 0, index: 0, .. })
    )));
    let _ = sess.finish();
}

#[test]
fn t3_07_fa7_x_fa5_live_light_to_dark_while_popup_open_and_focus_ring_active() {
    let (mock, mut bridge) = spawn_bridge("t3-07", MockFrescodConfig::default()).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();
    let _ = bridge.ensure_window(1, 640, 480).unwrap();

    // Open a popup AND draw keyboard focus ring + 1.5px caret in Light mode.
    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 5,
                parent_window: 1,
                anchor: [40.0, 40.0, 0.0, 0.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 160,
                height: 100,
                grab: true,
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("POPUP_OPEN");

    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        640,
        480,
        FEATURE_SCENE_V2,
        &[],
        &[
            SceneOp::NodeSetRectRounded {
                node_id: 1,
                z: 0,
                x: 19.0,
                y: 19.0,
                w: 182.0,
                h: 34.0,
                radius: radius::XS + 1.0,
                rgba: token("focus_ring").light_srgb,
            },
            SceneOp::NodeSetRectRounded {
                node_id: 2,
                z: 1,
                x: 24.0,
                y: 26.0,
                w: metrics::CARET_WIDTH,
                h: 20.0,
                radius: 0.0,
                rgba: token("accent_fg").light_srgb,
            },
            SceneOp::NodeSetRectRounded {
                node_id: 3,
                z: 1,
                x: 26.0,
                y: 26.0,
                w: 48.0,
                h: 20.0,
                radius: 0.0,
                rgba: token("selection_bg").light_srgb,
            },
        ],
        &mut out,
    )
    .expect("light focus+caret frame");

    let _ = mock.wait_for_frame_end(1, Duration::from_secs(1));
    // Push live Dark appearance while popup stays open.
    out.clear();
    mock.clear_ops();
    mock.inject_appearance(AppearancePayload {
        scheme: APPEARANCE_DARK,
        high_contrast: false,
        accent: 0,
        text_size_milli: 1000,
    });
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        let _ = bridge.poll_fresco_events(&mut out, Instant::now());
        if decode_host_messages(&out)
            .unwrap()
            .iter()
            .any(|m| matches!(m, HostMessage::Appearance(a) if a.scheme == appearance_scheme::DARK))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(decode_host_messages(&out)
        .unwrap()
        .iter()
        .any(|m| matches!(m, HostMessage::Appearance(a) if a.scheme == appearance_scheme::DARK)));

    // Re-theme both parent focus/caret AND popup surface to Dark tokens.
    send_frame_step(
        &mut bridge,
        1,
        1,
        2,
        640,
        480,
        FEATURE_SCENE_V2,
        &[],
        &[
            SceneOp::NodeSetRectRounded {
                node_id: 1,
                z: 0,
                x: 19.0,
                y: 19.0,
                w: 182.0,
                h: 34.0,
                radius: radius::XS + 1.0,
                rgba: token("focus_ring").dark_srgb,
            },
            SceneOp::NodeSetRectRounded {
                node_id: 2,
                z: 1,
                x: 24.0,
                y: 26.0,
                w: metrics::CARET_WIDTH,
                h: 20.0,
                radius: 0.0,
                rgba: token("accent_fg").dark_srgb,
            },
            SceneOp::NodeSetRectRounded {
                node_id: 3,
                z: 1,
                x: 26.0,
                y: 26.0,
                w: 48.0,
                h: 20.0,
                radius: 0.0,
                rgba: token("selection_bg").dark_srgb,
            },
        ],
        &mut out,
    )
    .expect("dark focus+caret frame");
    send_frame_step(
        &mut bridge,
        5,
        1,
        1,
        160,
        100,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetRectRounded {
            node_id: 1,
            z: 0,
            x: 0.0,
            y: 0.0,
            w: 160.0,
            h: 100.0,
            radius: radius::MD,
            rgba: token("bg_elevated").dark_srgb,
        }],
        &mut out,
    )
    .expect("dark popup surface");

    let ops = mock.wait_for_frame_end(2, Duration::from_secs(1));
    assert!(ops.iter().any(|o| match &o.decoded {
        DecodedFrescoOp::SceneNodeRect { node_id: 2, params } => {
            approx_rgba([params.r, params.g, params.b, params.a], token("accent_fg").dark_linear(), 1e-4)
        }
        _ => false,
    }));
    assert!(ops.iter().any(|o| match &o.decoded {
        DecodedFrescoOp::SceneNodeRect { node_id: 3, params } => {
            approx_rgba([params.r, params.g, params.b, params.a], token("selection_bg").dark_linear(), 1e-4)
        }
        _ => false,
    }));
}

#[test]
fn t3_08_fa8_x_fa1_clipped_scroll_group_wrapping_rect_texture_xf_and_text() {
    let (mock, mut bridge) = spawn_bridge("t3-08", MockFrescodConfig::default()).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();
    bridge
        .handle_guest_message(
            GuestMessage::FontOpen(FontOpen {
                req_id: 1,
                name: font_alias::SANS.to_string(),
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("FONT_OPEN");
    let fid = decode_host_messages(&out)
        .unwrap()
        .into_iter()
        .find_map(|m| match m {
            HostMessage::FontReply(r) => Some(r.font_id),
            _ => None,
        })
        .unwrap();
    out.clear();

    let (blob, slot_op) = make_solid_slot_blob(1, 16, 16, [0xE4, 0xE8, 0xEC, 0xFF]);
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        600,
        400,
        FEATURE_SCENE_V2,
        &[blob],
        &[
            slot_op,
            SceneOp::NodeSetGroup {
                node_id: 10,
                parent: None,
                order: 0,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                clip: Some([0.0, 40.0, 600.0, 400.0]),
                opacity: 1.0,
                flags: group_flags::SCROLL,
            },
            SceneOp::NodeSetRectRounded {
                node_id: 11,
                z: 0,
                x: 0.0,
                y: 40.0,
                w: 600.0,
                h: 32.0,
                radius: 0.0,
                rgba: token("bg_surface").light_srgb,
            },
            SceneOp::NodePlace { node_id: 11, parent: Some(10), order: 0 },
            SceneOp::NodeSetTextureXf {
                node_id: 12,
                slot_id: 1,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 72.0],
                w: 600.0,
                h: 200.0,
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                opacity: 1.0,
                clip: None,
            },
            SceneOp::NodePlace { node_id: 12, parent: Some(10), order: 1 },
            SceneOp::NodeSetTextRun {
                node_id: 13,
                font_id: fid,
                size_px: 13.0,
                weight: 400,
                x: 12.0,
                y: 48.0,
                rgba: token("text_primary").light_srgb,
                text: "Scrolled Header".into(),
            },
            SceneOp::NodePlace { node_id: 13, parent: Some(10), order: 2 },
        ],
        &mut out,
    )
    .expect("initial scroll viewport frame");

    let _ = mock.wait_for_frame_end(1, Duration::from_secs(1));
    // Frame 2: scroll group by -32.0 without re-uploading slot!
    mock.clear_ops();
    send_frame_step(
        &mut bridge,
        1,
        1,
        2,
        600,
        400,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetGroup {
            node_id: 10,
            parent: None,
            order: 0,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, -32.0],
            clip: Some([0.0, 40.0, 600.0, 400.0]),
            opacity: 1.0,
            flags: group_flags::SCROLL,
        }],
        &mut out,
    )
    .expect("scroll update frame");

    let ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert_eq!(
        ops.iter()
            .filter(|o| matches!(o.decoded, DecodedFrescoOp::SlotSet(_)))
            .count(),
        0,
        "scrolling group must not re-upload pixel slot"
    );
    assert!(ops.iter().any(|o| matches!(
        &o.decoded,
        DecodedFrescoOp::SceneNodeGroup { params, .. }
        if (params.transform[5] - (-32.0)).abs() < 1e-4
            && params.clip == Some([0.0, 40.0, 600.0, 400.0])
            && params.flags == group_flags::SCROLL
    )));
}

#[test]
fn t3_09_fa8_x_fa3_toolbar_texture_xf_icons_paired_with_measured_text_labels() {
    let (mock, mut bridge) = spawn_bridge("t3-09", MockFrescodConfig::default()).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();
    bridge
        .handle_guest_message(
            GuestMessage::FontOpen(FontOpen {
                req_id: 1,
                name: font_alias::SANS.to_string(),
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("FONT_OPEN");
    let fid = decode_host_messages(&out)
        .unwrap()
        .into_iter()
        .find_map(|m| match m {
            HostMessage::FontReply(r) => Some(r.font_id),
            _ => None,
        })
        .unwrap();

    let items = ["Add", "Extract", "Test", "Copy"];
    let (atlas, slot_op) = make_solid_slot_blob(1, 64, 16, [0x7B, 0x4F, 0x1E, 0xFF]);
    let mut ops = vec![slot_op];
    let mut cursor_x = 12.0f32;
    let mut label_xs = Vec::new();

    for (i, label) in items.iter().enumerate() {
        out.clear();
        bridge
            .handle_guest_message(
                GuestMessage::TextMeasure(TextMeasure {
                    req_id: (10 + i) as u32,
                    font_id: fid,
                    size_px: 13.0,
                    weight: 400,
                    text: (*label).to_string(),
                }),
                &mem,
                Some(&mut out),
                Instant::now(),
            )
            .expect("TEXT_MEASURE");
        let tw = decode_host_messages(&out)
            .unwrap()
            .into_iter()
            .find_map(|m| match m {
                HostMessage::TextMeasureReply(r) => Some(r.width_px),
                _ => None,
            })
            .unwrap();

        let u0 = (i as f32) * 0.25;
        ops.push(SceneOp::NodeSetTextureXf {
            node_id: 10 + i as u32,
            slot_id: 1,
            transform: [1.0, 0.0, 0.0, 1.0, cursor_x, 10.0],
            w: 16.0,
            h: 16.0,
            uv_rect: [u0, 0.0, u0 + 0.25, 1.0],
            opacity: 1.0,
            clip: None,
        });
        let lx = cursor_x + 20.0;
        label_xs.push((lx, lx + tw));
        ops.push(SceneOp::NodeSetTextRun {
            node_id: 20 + i as u32,
            font_id: fid,
            size_px: 13.0,
            weight: 400,
            x: lx,
            y: 12.0,
            rgba: token("text_primary").light_srgb,
            text: (*label).to_string(),
        });
        cursor_x = lx + tw + 16.0;
    }

    // Verify strictly non-overlapping X layout.
    for pair in label_xs.windows(2) {
        assert!(pair[1].0 > pair[0].1, "toolbar labels must not overlap");
    }
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        640,
        40,
        FEATURE_SCENE_V2,
        &[atlas],
        &ops,
        &mut out,
    )
    .expect("toolbar hybrid frame must succeed");

    let rec = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert_eq!(
        rec.iter()
            .filter(|o| matches!(o.decoded, DecodedFrescoOp::SlotSet(_)))
            .count(),
        1
    );
    assert_eq!(
        rec.iter()
            .filter(|o| matches!(o.decoded, DecodedFrescoOp::TextRunInstall(_)))
            .count(),
        items.len()
    );
}

#[test]
fn t3_10_fa5_x_fa9_light_only_manifest_and_hostile_appearance_wire_guard() {
    let toml = base_manifest_toml("appearance = \"light-only\"");
    assert_eq!(
        parse_manifest_appearance(&toml)
            .expect("light-only manifest must parse")
            .as_deref(),
        Some("light-only")
    );

    // Hostile forged TAG_APPEARANCE wire bytes (scheme=99, text_size_milli=9999) rejected.
    let mut bad_scheme = Appearance {
        scheme: 0,
        high_contrast: false,
        accent: 0,
        text_size_milli: 1000,
        host_features: FEATURE_SCENE_V2,
    }
    .encode()
    .unwrap();
    bad_scheme[0..4].copy_from_slice(&99u32.to_le_bytes());
    assert!(Appearance::decode(&bad_scheme).is_err());

    let mut bad_tsm = Appearance {
        scheme: 0,
        high_contrast: false,
        accent: 0,
        text_size_milli: 1000,
        host_features: FEATURE_SCENE_V2,
    }
    .encode()
    .unwrap();
    bad_tsm[9..13].copy_from_slice(&9999u32.to_le_bytes());
    assert!(Appearance::decode(&bad_tsm).is_err());

    // Live bridge with `with_force_light_only(true)` against Dark frescod clamps
    // both initial OP_APPEARANCE(Dark) and live Event::Appearance(Dark) to LIGHT
    // while preserving high_contrast, accent, text_size_milli, and host_features.
    let (mock, bridge) = spawn_bridge(
        "t3-10",
        MockFrescodConfig {
            initial_appearance: AppearancePayload {
                scheme: APPEARANCE_DARK,
                high_contrast: true,
                accent: 2,
                text_size_milli: 1250,
            },
            ..MockFrescodConfig::default()
        },
    )
    .unwrap();
    let bridge = bridge.with_force_light_only(true);
    let mut sess = StreamBridgeSession::start(bridge, 1, 1).unwrap();
    let msgs = sess.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Appearance(_)))
    });
    assert!(
        msgs.iter().any(|m| matches!(
            m,
            HostMessage::Appearance(a)
                if a.validate().is_ok()
                    && a.scheme == appearance_scheme::LIGHT
                    && a.high_contrast
                    && a.accent == 2
                    && a.text_size_milli == 1250
                    && (a.host_features & FEATURE_SCENE_V2) != 0
        )),
        "initial Dark appearance must clamp to LIGHT under force_light_only, got {msgs:?}"
    );

    mock.inject_appearance(AppearancePayload {
        scheme: APPEARANCE_DARK,
        high_contrast: true,
        accent: 4,
        text_size_milli: 1500,
    });
    let live = sess.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Appearance(_)))
    });
    assert!(
        live.iter().any(|m| matches!(
            m,
            HostMessage::Appearance(a)
                if a.validate().is_ok()
                    && a.scheme == appearance_scheme::LIGHT
                    && a.high_contrast
                    && a.accent == 4
                    && a.text_size_milli == 1500
                    && (a.host_features & FEATURE_SCENE_V2) != 0
        )),
        "live Dark appearance must clamp to LIGHT under force_light_only, got {live:?}"
    );
    let _ = sess.finish();
}

#[test]
fn t3_11_fa1_x_fa9_per_window_cap_exhaustion_on_win1_does_not_starve_win2() {
    let (_mock, mut bridge) = spawn_bridge("t3-11", MockFrescodConfig::default()).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();

    // Fill Window 1 to exact MAX_V2_NODES_PER_WINDOW (16_384).
    let win1_ops: Vec<SceneOp> = (1..=(MAX_V2_NODES_PER_WINDOW as u32))
        .map(|id| SceneOp::NodeSetRectRounded {
            node_id: id,
            z: 0,
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
            radius: 0.0,
            rgba: [0xFA, 0xFB, 0xFC, 0xFF],
        })
        .collect();
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        400,
        300,
        FEATURE_SCENE_V2,
        &[],
        &win1_ops,
        &mut out,
    )
    .expect("win1 exact cap must succeed");

    // 16_385th node on Window 1 rejected.
    assert!(send_frame_step(
        &mut bridge,
        1,
        1,
        2,
        400,
        300,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetRectRounded {
            node_id: (MAX_V2_NODES_PER_WINDOW as u32) + 1,
            z: 0,
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
            radius: 0.0,
            rgba: [0xFA, 0xFB, 0xFC, 0xFF],
        }],
        &mut out,
    )
    .is_err());

    // Window 2 on the SAME connection must still accept new nodes, FONT_OPEN, and POPUP_OPEN!
    send_frame_step(
        &mut bridge,
        2,
        1,
        1,
        400,
        300,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetRectRounded {
            node_id: 1,
            z: 0,
            x: 0.0,
            y: 0.0,
            w: 400.0,
            h: 300.0,
            radius: 0.0,
            rgba: token("bg_canvas").light_srgb,
        }],
        &mut out,
    )
    .expect("win2 must not be starved by win1 cap exhaustion");

    out.clear();
    bridge
        .handle_guest_message(
            GuestMessage::FontOpen(FontOpen {
                req_id: 5,
                name: font_alias::SANS.to_string(),
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("FONT_OPEN must stay functional");
    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 99,
                parent_window: 2,
                anchor: [10.0, 10.0, 20.0, 20.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 120,
                height: 80,
                grab: false,
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("POPUP_OPEN on win2 must stay functional");
}

#[test]
fn t3_12_fa6_x_fa9_forum_status_denied_and_max_valid_vs_overcap_app_menu() {
    // 1. Over-cap 9 sections rejected at wire layer.
    assert!(AppMenuMessage {
        window: 1,
        app_name: "CapTest".into(),
        sections: (0..=MAX_APP_MENU_SECTIONS)
            .map(|i| AppMenuSection {
                title: format!("M{i}"),
                items: vec![],
            })
            .collect(),
    }
    .validate()
    .is_err());

    // 2. Max-valid 8 sections x 32 items passes live mock forum-status.sock cleanly.
    let status_ok = MockForumStatusServer::spawn(MockForumStatusMode::Normal).unwrap();
    let client_ok = ForumMenuClient::try_connect_path(status_ok.path()).expect("connect ok");
    let (_mock_ok, mut bridge_ok) =
        spawn_bridge_with_forum_menu("t3-12-ok", MockFrescodConfig::default(), client_ok).unwrap();
    let max_valid = AppMenuMessage {
        window: 1,
        app_name: "CapTest".into(),
        sections: (0..MAX_APP_MENU_SECTIONS)
            .map(|s| AppMenuSection {
                title: format!("Sec{s}"),
                items: (0..MAX_APP_MENU_ITEMS)
                    .map(|i| AppMenuItem::Action {
                        label: format!("Item{i}"),
                        enabled: true,
                    })
                    .collect(),
            })
            .collect(),
    };
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();
    bridge_ok
        .handle_guest_message(
            GuestMessage::AppMenu(max_valid),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("max-valid 8x32 AppMenu must succeed");
    let rec = status_ok.wait_for_recorded(1, Duration::from_secs(1));
    assert!(matches!(
        rec.first(),
        Some(ToStatus::SetAppMenu { menus, .. }) if menus.len() == MAX_APP_MENU_SECTIONS
    ));

    // 3. Denied server degrades gracefully without crashing bridge (Invariant I1).
    let status_denied = MockForumStatusServer::spawn(MockForumStatusMode::Denied {
        message: "status-item capability absent".into(),
    })
    .unwrap();
    if let Some(mut c) = ForumMenuClient::try_connect_path(status_denied.path()) {
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline && c.is_available() {
            let _ = c.poll_picked();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!c.is_available());
    }
}
