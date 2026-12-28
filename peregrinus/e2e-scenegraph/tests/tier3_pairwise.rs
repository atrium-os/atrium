//! Tier 3 — Cross-Feature Pairwise Combinations (15 opaque-box tests: `t3_01`..`t3_15`).
//!
//! Aligned 1:1 with `TEST_INFRA.md` §2.

#![forbid(unsafe_code)]

use std::time::{Duration, Instant};

use forum_ctl::ToStatus;
use fresco_protocol::{
    color_atlas_slot, focus_cause as fresco_focus_cause, popup_align, popup_dismiss, popup_side,
    AppearancePayload, FillPaint as FrescoFillPaint, PopupDismissedEvent, PopupPlacedEvent,
    SlotKind, TextureFormat, WindowFocusChangedEvent, APPEARANCE_DARK, APPEARANCE_LIGHT,
    GLYPH_COLOR,
};
use peregrinus_bridge::{
    BridgeError, ForumMenuClient, SliceGuestMemory, MAX_BAND_BYTES, MAX_TEXTURE_BYTES,
    MAX_V2_NODES_PER_WINDOW,
};
use peregrinus_e2e_scenegraph::guest::{
    assert_zero_forbidden_win_blue, base_manifest_toml, decode_host_messages,
    make_color_emoji_glyph, make_glyph_run_op, make_mono_glyph, make_paired_color_atlas_blob,
    make_r8_atlas_blob, make_rgba8_slot_update_region, make_solid_slot_blob, make_texture_persp_op,
    parse_manifest_appearance, persp_rotate_y, send_frame_step, spawn_bridge,
    spawn_bridge_with_forum_menu, StreamBridgeSession, ALL_V2_PART3_FEATURES, PART3_FEATURES,
};
use peregrinus_e2e_scenegraph::mock_forum_status::{MockForumStatusMode, MockForumStatusServer};
use peregrinus_e2e_scenegraph::mock_frescod::{
    find_glyph_runs, find_slot_sets, find_slot_updates, find_texture_persps, DecodedFrescoOp,
    MockFrescodConfig, RecordedFrescoOp,
};
use peregrinus_e2e_scenegraph::tokens::{
    approx_rgba, font_alias, metrics, radius, srgb8_to_linear_rgba, srgb8_to_srgb_f32, token,
};
use peregrinus_wire::{
    appearance_scheme, fill_rule, fill_verb, focus_cause, group_flags, op, Ack, AppMenuItem,
    AppMenuMessage, AppMenuPicked, AppMenuSection, Appearance, FillPaint, FontOpen, FrameBegin,
    GradientStop, GuestMessage, HostMessage, InputEvent, OpRecord, PopupEvent, PopupOpen, SceneOp,
    TextMeasure, WireError, FEATURE_APP_MENU, FEATURE_GLYPH_RUN, FEATURE_POPUPS, FEATURE_SCENE_V2,
    MAX_APP_MENU_ITEMS, MAX_APP_MENU_SECTIONS,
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

#[test]
fn t3_13_fa11_glyph_run_live_appearance_dark_switch_and_gradient_color_space() {
    let (mock, bridge) = spawn_bridge("t3-13", MockFrescodConfig::default()).unwrap();
    let mut sess = StreamBridgeSession::start(bridge, 1, 1).unwrap();

    // 1. Initial Light appearance advertises Part 3 features.
    let init = sess.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Appearance(_)))
    });
    assert!(init.iter().any(|m| matches!(
        m,
        HostMessage::Appearance(a)
            if a.scheme == appearance_scheme::LIGHT
                && (a.host_features & PART3_FEATURES) == PART3_FEATURES
    )));

    // 2. Frame 1 (Light): clipped group containing rounded rect, linear-gradient fill,
    //    and mono + colour-emoji glyph run.
    let (r8_blob, r8_op) = make_r8_atlas_blob(100, 128, 128, 0xE0);
    let (_color_slot, color_blob, color_op) =
        make_paired_color_atlas_blob(100, 128, 128, [0xEE, 0xAA, 0x33, 0xFF]);
    let grad_stop0_light = [0x80, 0x80, 0x80, 0xFF];
    let grad_stop1_light = [0xD0, 0xC0, 0xB0, 0xFF];
    let glyphs = vec![
        make_mono_glyph(0.0, 0.0, 0, 0, 10, 14, 0.0, 12.0),
        make_color_emoji_glyph(12.0, 0.0, 8, 8, 16, 16, 0.0, 14.0),
    ];

    sess.send_frame(
        FrameBegin {
            window: 1,
            epoch: 1,
            base: 0,
            version: 1,
            width: 800,
            height: 500,
            features: FEATURE_SCENE_V2 | PART3_FEATURES,
        },
        &[r8_blob, color_blob],
        &[
            r8_op,
            color_op,
            SceneOp::NodeSetGroup {
                node_id: 1,
                parent: None,
                order: 0,
                transform: [1.0, 0.0, 0.0, 1.0, 16.0, 16.0],
                opacity: 1.0,
                clip: Some([0.0, 0.0, 768.0, 468.0]),
                flags: 0,
            },
            SceneOp::NodeSetRectRounded {
                node_id: 2,
                z: 0,
                x: 0.0,
                y: 0.0,
                w: 768.0,
                h: 468.0,
                radius: radius::MD,
                rgba: token("bg_surface").light_srgb,
            },
            SceneOp::NodePlace {
                node_id: 2,
                parent: Some(1),
                order: 0,
            },
            SceneOp::NodeSetFill {
                node_id: 3,
                rule: fill_rule::NONZERO,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                opacity: 1.0,
                clip: None,
                paint: FillPaint::Linear {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 200.0,
                    y1: 0.0,
                    stops: vec![
                        GradientStop {
                            offset: 0.0,
                            rgba: grad_stop0_light,
                        },
                        GradientStop {
                            offset: 1.0,
                            rgba: grad_stop1_light,
                        },
                    ],
                },
                verbs: vec![
                    fill_verb::MOVE,
                    fill_verb::LINE,
                    fill_verb::LINE,
                    fill_verb::LINE,
                    fill_verb::CLOSE,
                ],
                points: vec![[12.0, 12.0], [212.0, 12.0], [212.0, 60.0], [12.0, 60.0]],
            },
            SceneOp::NodePlace {
                node_id: 3,
                parent: Some(1),
                order: 1,
            },
            make_glyph_run_op(
                4,
                20.0,
                40.0,
                100,
                128,
                128,
                token("text_primary").light_srgb,
                glyphs.clone(),
            ),
            SceneOp::NodePlace {
                node_id: 4,
                parent: Some(1),
                order: 2,
            },
        ],
    )
    .expect("Light frame must send");

    let ops_light = mock.wait_until(Duration::from_secs(1), |ops| {
        ops.iter()
            .position(|o| matches!(o.decoded, DecodedFrescoOp::SceneFrameEnd))
            .is_some_and(|end_idx| {
                ops[end_idx + 1..]
                    .iter()
                    .any(|o| matches!(o.decoded, DecodedFrescoOp::WindowPresent(_)))
            })
    });
    assert!(
        ops_light
            .iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::SceneFrameEnd)),
        "Light frame must emit SceneFrameEnd"
    );
    assert!(
        ops_light
            .iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::WindowPresent(_))),
        "Light frame must emit WindowPresent before clear_ops"
    );
    let light_acks = sess.read_until(Duration::from_secs(1), |ms| {
        ms.iter().any(|m| {
            matches!(
                m,
                HostMessage::Ack(Ack::Holds {
                    window: 1,
                    version: 1,
                    ..
                })
            )
        })
    });
    assert!(
        light_acks.iter().any(|m| matches!(
            m,
            HostMessage::Ack(Ack::Holds {
                window: 1,
                version: 1,
                ..
            })
        )),
        "Light frame must emit HostMessage::Ack(version=1), got {light_acks:?}"
    );
    let r8_sets = find_slot_sets(&ops_light, Some(TextureFormat::R8Unorm));
    let rgba_sets = find_slot_sets(&ops_light, Some(TextureFormat::Rgba8UnormSrgb));
    assert_eq!(r8_sets.len(), 1);
    assert_eq!(rgba_sets.len(), 1);
    assert_eq!(color_atlas_slot(r8_sets[0].1.slot_id), rgba_sets[0].1.slot_id);
    assert_zero_forbidden_win_blue(&ops_light);

    // 3. Inject live Dark appearance -> verify guest receives DARK with Part 3 bits intact.
    mock.clear_ops();
    mock.inject_appearance(AppearancePayload {
        scheme: APPEARANCE_DARK,
        high_contrast: false,
        accent: 0,
        text_size_milli: 1000,
    });
    let dark_msgs = sess.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| {
            matches!(
                m,
                HostMessage::Appearance(a) if a.scheme == appearance_scheme::DARK
            )
        })
    });
    assert!(dark_msgs.iter().any(|m| matches!(
        m,
        HostMessage::Appearance(a)
            if a.scheme == appearance_scheme::DARK
                && (a.host_features & PART3_FEATURES) == PART3_FEATURES
    )));

    // 4. Frame 2 (Dark): re-theme rect & glyph run with Dark midtone tokens while gradient stops remain sRGB.
    let dark_text_mid = token("text_secondary").dark_srgb;
    let grad_stop0_dark = [0x80, 0x60, 0x40, 0xFF];
    let grad_stop1_dark = [0xE0, 0xD0, 0xC0, 0xFF];
    sess.send_frame(
        FrameBegin {
            window: 1,
            epoch: 1,
            base: 1,
            version: 2,
            width: 800,
            height: 500,
            features: FEATURE_SCENE_V2 | PART3_FEATURES,
        },
        &[],
        &[
            SceneOp::NodeSetRectRounded {
                node_id: 2,
                z: 0,
                x: 0.0,
                y: 0.0,
                w: 768.0,
                h: 468.0,
                radius: radius::MD,
                rgba: token("bg_surface").dark_srgb,
            },
            SceneOp::NodeSetFill {
                node_id: 3,
                rule: fill_rule::NONZERO,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                opacity: 1.0,
                clip: None,
                paint: FillPaint::Linear {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 200.0,
                    y1: 0.0,
                    stops: vec![
                        GradientStop {
                            offset: 0.0,
                            rgba: grad_stop0_dark,
                        },
                        GradientStop {
                            offset: 1.0,
                            rgba: grad_stop1_dark,
                        },
                    ],
                },
                verbs: vec![
                    fill_verb::MOVE,
                    fill_verb::LINE,
                    fill_verb::LINE,
                    fill_verb::LINE,
                    fill_verb::CLOSE,
                ],
                points: vec![[12.0, 12.0], [212.0, 12.0], [212.0, 60.0], [12.0, 60.0]],
            },
            make_glyph_run_op(4, 20.0, 40.0, 100, 128, 128, dark_text_mid, glyphs),
        ],
    )
    .expect("Dark re-frame must send");

    let ops_dark = mock.wait_until(Duration::from_secs(1), |ops| {
        ops.iter()
            .position(|o| matches!(o.decoded, DecodedFrescoOp::SceneFrameEnd))
            .is_some_and(|end_idx| {
                ops[end_idx + 1..]
                    .iter()
                    .any(|o| matches!(o.decoded, DecodedFrescoOp::WindowPresent(_)))
            })
    });
    assert!(
        ops_dark
            .iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::SceneFrameEnd)),
        "Dark frame must emit SceneFrameEnd"
    );
    assert!(
        ops_dark
            .iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::WindowPresent(_))),
        "Dark frame must emit WindowPresent"
    );
    // Verify Dark rect is IEC-linearized.
    assert!(ops_dark.iter().any(|o| match &o.decoded {
        DecodedFrescoOp::SceneNodeRect { params, .. } => approx_rgba(
            [params.r, params.g, params.b, params.a],
            token("bg_surface").dark_linear(),
            1e-4,
        ),
        _ => false,
    }));
    // Verify Dark glyph run is IEC-linearized (strictly distinct from raw sRGB) & preserves emoji flag.
    let dark_runs = find_glyph_runs(&ops_dark);
    assert_eq!(dark_runs.len(), 1);
    let gr = &dark_runs[0].2;
    assert!(approx_rgba(
        [gr.r, gr.g, gr.b, gr.a],
        srgb8_to_linear_rgba(dark_text_mid),
        1e-4
    ));
    assert!((gr.r - (f32::from(dark_text_mid[0]) / 255.0)).abs() > 0.15);
    assert_eq!(gr.glyphs[1].atlas_u, 8 | GLYPH_COLOR);

    // Verify Linear gradient stops remain unlinearized sRGB.
    let mut checked_grad = false;
    for op_rec in &ops_dark {
        if let DecodedFrescoOp::SceneNodeFill { params, .. } = &op_rec.decoded {
            if let FrescoFillPaint::Linear { stops, .. } = &params.paint {
                assert_eq!(stops.len(), 2);
                assert!(approx_rgba(
                    [stops[0].r, stops[0].g, stops[0].b, stops[0].a],
                    srgb8_to_srgb_f32(grad_stop0_dark),
                    1e-4
                ));
                assert!(approx_rgba(
                    [stops[1].r, stops[1].g, stops[1].b, stops[1].a],
                    srgb8_to_srgb_f32(grad_stop1_dark),
                    1e-4
                ));
                checked_grad = true;
            }
        }
    }
    assert!(checked_grad, "must observe Dark linear gradient fill");
    assert_zero_forbidden_win_blue(&ops_dark);
    let dark_acks = sess.read_until(Duration::from_secs(1), |ms| {
        ms.iter().any(|m| {
            matches!(
                m,
                HostMessage::Ack(Ack::Holds {
                    window: 1,
                    version: 2,
                    ..
                })
            )
        })
    });
    assert!(
        dark_acks.iter().any(|m| matches!(
            m,
            HostMessage::Ack(Ack::Holds {
                window: 1,
                version: 2,
                ..
            })
        )),
        "Dark frame must emit HostMessage::Ack(version=2) before shutdown, got {dark_acks:?}"
    );
    let _ = sess.finish().expect("clean session shutdown");
}

#[test]
fn t3_14_fa11_texture_persp_group_clip_opacity_scroll_and_z_order() {
    let (mock, mut bridge) = spawn_bridge("t3-14", MockFrescodConfig::default()).unwrap();
    let (card_blob, card_slot_op) = make_solid_slot_blob(10, 128, 128, [0x44, 0x66, 0x88, 0xFF]);
    let (r8_blob, r8_slot_op) = make_r8_atlas_blob(11, 128, 64, 0xDD);
    let h_frame1 = persp_rotate_y(400.0, 260.0, 260.0, 160.0, 600.0, 30.0);
    let mut out = Vec::new();

    // Frame 1: scrolled/clipped/translucent group with backdrop rect (order 0),
    // 3D texture_persp card (order 1), and glyph_run caption (order 2).
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        800,
        600,
        FEATURE_SCENE_V2 | PART3_FEATURES,
        &[card_blob, r8_blob],
        &[
            card_slot_op,
            r8_slot_op,
            SceneOp::NodeSetGroup {
                node_id: 100,
                parent: None,
                order: 0,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, -48.0],
                opacity: 0.85,
                clip: Some([20.0, 20.0, 780.0, 580.0]),
                flags: 0,
            },
            SceneOp::NodeSetRectRounded {
                node_id: 101,
                z: 0,
                x: 40.0,
                y: 80.0,
                w: 720.0,
                h: 400.0,
                radius: radius::LG,
                rgba: token("bg_elevated").light_srgb,
            },
            SceneOp::NodePlace {
                node_id: 101,
                parent: Some(100),
                order: 0,
            },
            make_texture_persp_op(
                102,
                10,
                h_frame1,
                [0.0, 0.0, 1.0, 1.0],
                0.95,
                Some([220.0, 140.0, 580.0, 380.0]),
            ),
            SceneOp::NodePlace {
                node_id: 102,
                parent: Some(100),
                order: 1,
            },
            make_glyph_run_op(
                103,
                280.0,
                420.0,
                11,
                128,
                64,
                token("text_primary").light_srgb,
                vec![make_mono_glyph(0.0, 0.0, 0, 0, 12, 16, 0.0, 14.0)],
            ),
            SceneOp::NodePlace {
                node_id: 103,
                parent: Some(100),
                order: 2,
            },
        ],
        &mut out,
    )
    .expect("Frame 1 group+persp+glyph composition must succeed");

    let ops1 = mock.wait_until(Duration::from_secs(1), |ops| {
        ops.iter()
            .position(|o| matches!(o.decoded, DecodedFrescoOp::SceneFrameEnd))
            .is_some_and(|end_idx| {
                ops[end_idx + 1..]
                    .iter()
                    .any(|o| matches!(o.decoded, DecodedFrescoOp::WindowPresent(_)))
            })
    });
    assert!(
        ops1.iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::SceneFrameEnd)),
        "Frame 1 must emit SceneFrameEnd"
    );
    assert!(
        ops1.iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::WindowPresent(_))),
        "Frame 1 must emit WindowPresent before clear_ops"
    );
    let counts_after_f1 = bridge.window_scene_counts(1).expect("window 1 scene counts");
    assert_eq!(counts_after_f1.1, 1, "expected 1 retained group");

    let group_fnode = ops1
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeGroup { node_id, params } => {
                assert_eq!(params.transform, [1.0, 0.0, 0.0, 1.0, 0.0, -48.0]);
                assert!((params.opacity - 0.85).abs() < 1e-6);
                assert_eq!(params.clip, Some([20.0, 20.0, 780.0, 580.0]));
                Some(*node_id)
            }
            _ => None,
        })
        .expect("expected SceneNodeGroup");
    let rect_fnode = ops1
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeRect { node_id, .. } => Some(*node_id),
            _ => None,
        })
        .expect("expected SceneNodeRect");
    let persps1 = find_texture_persps(&ops1);
    assert_eq!(persps1.len(), 1);
    let persp_fnode = persps1[0].1;
    assert_eq!(persps1[0].2.homography, h_frame1);
    let runs1 = find_glyph_runs(&ops1);
    assert_eq!(runs1.len(), 1);
    let glyph_fnode = runs1[0].1;

    let order_of = |ops: &[peregrinus_e2e_scenegraph::mock_frescod::RecordedFrescoOp], nid: u32| {
        ops.iter()
            .find_map(|o| match &o.decoded {
                DecodedFrescoOp::SceneNodePlace { node_id, params }
                    if *node_id == nid && params.parent == Some(group_fnode) =>
                {
                    Some(params.order)
                }
                _ => None,
            })
            .expect("missing SceneNodePlace")
    };
    let o_rect = order_of(&ops1, rect_fnode);
    let o_persp = order_of(&ops1, persp_fnode);
    let o_glyph = order_of(&ops1, glyph_fnode);
    assert!(
        o_rect < o_persp && o_persp < o_glyph,
        "painter's order must hold: rect({o_rect}) < persp({o_persp}) < glyph({o_glyph})"
    );

    // Frame 2: retained-ID scroll + angle animation updates same nodes with zero leak.
    mock.clear_ops();
    out.clear();
    let h_frame2 = persp_rotate_y(400.0, 260.0, 260.0, 160.0, 600.0, -25.0);
    send_frame_step(
        &mut bridge,
        1,
        1,
        2,
        800,
        600,
        FEATURE_SCENE_V2 | PART3_FEATURES,
        &[],
        &[
            SceneOp::NodeSetGroup {
                node_id: 100,
                parent: None,
                order: 0,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, -96.0],
                opacity: 0.90,
                clip: Some([20.0, 20.0, 780.0, 580.0]),
                flags: 0,
            },
            make_texture_persp_op(
                102,
                10,
                h_frame2,
                [0.0, 0.0, 1.0, 1.0],
                0.95,
                Some([220.0, 140.0, 580.0, 380.0]),
            ),
            make_glyph_run_op(
                103,
                280.0,
                420.0,
                11,
                128,
                64,
                token("text_secondary").light_srgb,
                vec![make_mono_glyph(2.0, 0.0, 0, 0, 12, 16, 0.0, 14.0)],
            ),
        ],
        &mut out,
    )
    .expect("Frame 2 retained-ID update must succeed");

    let ops2 = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert_eq!(
        bridge.window_scene_counts(1),
        Some(counts_after_f1),
        "retained-ID update must not leak nodes or groups"
    );
    let persps2 = find_texture_persps(&ops2);
    assert_eq!(persps2.len(), 1);
    assert_eq!(persps2[0].1, persp_fnode, "persp Fresco node ID must be reused");
    assert_eq!(persps2[0].2.homography, h_frame2);
    let runs2 = find_glyph_runs(&ops2);
    assert_eq!(runs2.len(), 1);
    assert_eq!(runs2[0].1, glyph_fnode, "glyph_run Fresco node ID must be reused");
    assert_zero_forbidden_win_blue(&ops2);
}

#[test]
fn t3_15_fa11_color_emoji_twin_slot_clear_budget_and_app_menu_popup_coexistence() {
    let status = MockForumStatusServer::spawn(MockForumStatusMode::Normal).unwrap();
    let forum_client = ForumMenuClient::try_connect_path(status.path()).expect("connect forum");
    let cfg = MockFrescodConfig {
        scale_milli: 2000, // 2x HiDPI
        ..MockFrescodConfig::default()
    };
    let (mock, mut bridge) = spawn_bridge_with_forum_menu("t3-15", cfg, forum_client).unwrap();
    // Enable SHM slots to prove the colour-emoji twin bypasses SHM ring for SlotUpdateRegion.
    bridge.set_shm_slots(true, 2);

    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();
    let now = Instant::now();

    // 1. Window 1: bind R8 atlas + paired RGBA8 colour-emoji twin + incremental SlotUpdateRegion(Rgba8).
    let (r8_blob, r8_op) = make_r8_atlas_blob(200, 128, 128, 0xFF);
    let (color_slot, color_blob, color_op) =
        make_paired_color_atlas_blob(200, 128, 128, [0xDD, 0x88, 0x22, 0xFF]);
    let color_patch = vec![0xAA; 8 * 8 * 4];
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        800,
        600,
        ALL_V2_PART3_FEATURES,
        &[r8_blob, color_blob],
        &[
            r8_op,
            color_op,
            make_rgba8_slot_update_region(color_slot, 4, 4, 8, 8, color_patch.clone()),
            make_glyph_run_op(
                10,
                16.0,
                32.0,
                200,
                128,
                128,
                token("text_primary").light_srgb,
                vec![
                    make_mono_glyph(0.0, 0.0, 0, 0, 10, 14, 0.0, 12.0),
                    make_color_emoji_glyph(12.0, 0.0, 4, 4, 16, 16, 0.0, 14.0),
                ],
            ),
        ],
        &mut out,
    )
    .expect("Window 1 twin slot with SHM enabled must succeed");

    let ops1 = mock.wait_until(Duration::from_secs(1), |ops| {
        ops.iter()
            .position(|o| matches!(o.decoded, DecodedFrescoOp::SceneFrameEnd))
            .is_some_and(|end_idx| {
                ops[end_idx + 1..]
                    .iter()
                    .any(|o| matches!(o.decoded, DecodedFrescoOp::WindowPresent(_)))
            })
    });
    assert!(
        ops1.iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::SceneFrameEnd)),
        "Window 1 frame must emit SceneFrameEnd"
    );
    assert!(
        ops1.iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::WindowPresent(_))),
        "Window 1 frame must emit WindowPresent before clear_ops"
    );
    let fwin1 = bridge.fresco_window_id(1).unwrap();
    // Verify RGBA8 twin bypassed OP_SLOT_SET_SHM and used OP_SLOT_SET paired with R8 slot.
    assert!(
        !ops1.iter().any(|o| matches!(o.decoded, DecodedFrescoOp::SlotSetShm(_))),
        "colour-emoji twin slot must bypass SHM ring so SlotUpdateRegion works"
    );
    let r8_1 = find_slot_sets(&ops1, Some(TextureFormat::R8Unorm));
    let rgba_1 = find_slot_sets(&ops1, Some(TextureFormat::Rgba8UnormSrgb));
    assert_eq!(r8_1.len(), 1);
    assert_eq!(rgba_1.len(), 1);
    let r8_fslot = r8_1[0].1.slot_id;
    let rgba_fslot = rgba_1[0].1.slot_id;
    assert_eq!(color_atlas_slot(r8_fslot), rgba_fslot);
    let updates_1 = find_slot_updates(&ops1, Some(rgba_fslot));
    assert_eq!(updates_1.len(), 1);
    assert_eq!(updates_1[0].1.bytes, color_patch);

    // 2. Lift APP_MENU over live MockForumStatusServer and receive AppMenuPicked.
    out.clear();
    bridge
        .handle_guest_message(
            GuestMessage::AppMenu(AppMenuMessage {
                window: 1,
                app_name: "GtkDemo".into(),
                sections: vec![AppMenuSection {
                    title: "File".into(),
                    items: vec![AppMenuItem::Action {
                        label: "Save".into(),
                        enabled: true,
                    }],
                }],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("TAG_APP_MENU must succeed");
    let rec_menu = status.wait_for_recorded(1, Duration::from_secs(1));
    assert!(matches!(rec_menu.first(), Some(ToStatus::SetAppMenu { .. })));
    status.inject_picked(0, 0);
    let mut picked = None;
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline && picked.is_none() {
        out.clear();
        bridge.poll_fresco_events(&mut out, Instant::now()).unwrap();
        for m in decode_host_messages(&out).unwrap() {
            if let HostMessage::AppMenuPicked(p) = m {
                picked = Some(p);
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        picked,
        Some(AppMenuPicked {
            window: 1,
            menu: 0,
            index: 0,
        })
    );

    // 3. Open 2x HiDPI POPUP, bind popup-local R8 atlas & glyph run, verify parent intact, then dismiss.
    out.clear();
    mock.clear_ops();
    let budget_before_popup = bridge.texture_used_bytes();
    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 50,
                parent_window: 1,
                anchor: [40.0, 60.0, 100.0, 24.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 240,
                height: 160,
                grab: true,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("POPUP_OPEN must succeed");
    let fpopup = bridge.fresco_window_id(50).expect("popup fresco id");
    let (pop_r8_blob, pop_r8_op) = make_r8_atlas_blob(300, 64, 64, 0xCC);
    send_frame_step(
        &mut bridge,
        50,
        1,
        1,
        240,
        160,
        FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN | FEATURE_POPUPS,
        &[pop_r8_blob],
        &[
            pop_r8_op,
            make_glyph_run_op(
                501,
                8.0,
                16.0,
                300,
                64,
                64,
                token("text_primary").light_srgb,
                vec![make_mono_glyph(0.0, 0.0, 0, 0, 8, 12, 0.0, 10.0)],
            ),
        ],
        &mut out,
    )
    .expect("popup-local R8 glyph run frame must succeed");
    let pop_ops = mock.wait_until(Duration::from_secs(1), |ops| {
        ops.iter()
            .position(|o| matches!(o.decoded, DecodedFrescoOp::SceneFrameEnd))
            .is_some_and(|end_idx| {
                ops[end_idx + 1..].iter().any(|o| {
                    matches!(
                        o.decoded,
                        DecodedFrescoOp::WindowPresent(ref p) if p.window_id == fpopup
                    )
                })
            })
    });
    assert!(
        pop_ops
            .iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::SceneFrameEnd)),
        "popup frame must emit SceneFrameEnd"
    );
    assert!(
        pop_ops.iter().any(|o| {
            matches!(
                o.decoded,
                DecodedFrescoOp::WindowPresent(ref p) if p.window_id == fpopup
            )
        }),
        "popup frame must emit WindowPresent for fpopup"
    );
    assert!(pop_ops.iter().any(|o| {
        o.target_window_id == fpopup && matches!(o.decoded, DecodedFrescoOp::SceneNodeGlyphRun { .. })
    }));
    assert_eq!(bridge.texture_used_bytes(), budget_before_popup + 64 * 64);

    // Dismiss popup -> verify popup budget reclaimed & parent slots untouched.
    mock.inject_popup_dismissed(PopupDismissedEvent {
        window_id: fpopup,
        reason: popup_dismiss::PRESS_OUTSIDE,
    });
    let mut got_dismiss = false;
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline && !got_dismiss {
        out.clear();
        bridge.poll_fresco_events(&mut out, Instant::now()).unwrap();
        for m in decode_host_messages(&out).unwrap() {
            if matches!(m, HostMessage::PopupEvent(PopupEvent::Dismissed { popup_id: 50, .. })) {
                got_dismiss = true;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(got_dismiss, "must receive PopupEvent::Dismissed");
    assert_eq!(
        bridge.texture_used_bytes(),
        budget_before_popup,
        "popup dismissal must reclaim popup R8 slot budget"
    );
    assert!(mock.bound_slot(fwin1, r8_fslot).is_some());
    assert!(mock.bound_slot(fwin1, rgba_fslot).is_some());

    // 4. Clear Window 1's slots -> verify 0 budget -> exhaust 96 MiB R8 TextureBudget on Window 2,
    //    reclaim via SlotClear, and verify hostile Window 2 op leaves Window 1 isolated.
    out.clear();
    send_frame_step(
        &mut bridge,
        1,
        1,
        2,
        800,
        600,
        ALL_V2_PART3_FEATURES,
        &[],
        &[
            SceneOp::SlotClear { slot_id: 200 },
            SceneOp::SlotClear {
                slot_id: color_slot,
            },
        ],
        &mut out,
    )
    .expect("SlotClear Window 1 slots");
    assert_eq!(bridge.texture_used_bytes(), 0);

    // Six 4096 x 4095 R8 slots = 100_638_720 B <= 96 MiB (100_663_296 B).
    for slot_idx in 0..6u32 {
        out.clear();
        let (b, op) = make_r8_atlas_blob(1000 + slot_idx, 4096, 4095, 0x42);
        send_frame_step(
            &mut bridge,
            2,
            1,
            1 + u64::from(slot_idx),
            640,
            480,
            FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN,
            &[b],
            &[op],
            &mut out,
        )
        .expect("R8 slot within 96 MiB budget must succeed");
    }
    let used_six = 6u64 * (MAX_BAND_BYTES as u64);
    assert_eq!(used_six, 100_638_720);
    assert_eq!(bridge.texture_used_bytes(), used_six);

    // 7th R8 slot (250 x 100 = 25_000 B) exceeds 96 MiB (100_663_296 B) -> TextureBudgetExceeded.
    out.clear();
    let (over_blob, over_op) = make_r8_atlas_blob(1006, 250, 100, 0x11);
    let budget_err = send_frame_step(
        &mut bridge,
        2,
        1,
        7,
        640,
        480,
        FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN,
        &[over_blob.clone()],
        &[over_op.clone()],
        &mut out,
    )
    .unwrap_err();
    assert!(
        matches!(
            budget_err,
            BridgeError::TextureBudgetExceeded {
                used,
                requested: 25_000,
                limit
            } if used == used_six && limit == MAX_TEXTURE_BYTES
        ),
        "expected TextureBudgetExceeded, got {budget_err:?}"
    );
    assert_eq!(
        bridge.texture_used_bytes(),
        used_six,
        "failed upload must not leak TextureBudget"
    );

    // SlotClear one R8 slot -> reclaims exact 16_773_120 B -> 7th upload now succeeds.
    out.clear();
    send_frame_step(
        &mut bridge,
        2,
        1,
        8,
        640,
        480,
        FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN,
        &[],
        &[SceneOp::SlotClear { slot_id: 1000 }],
        &mut out,
    )
    .expect("SlotClear must reclaim R8 budget");
    assert_eq!(bridge.texture_used_bytes(), 5u64 * (MAX_BAND_BYTES as u64));
    let fwin2 = bridge.fresco_window_id(2).expect("window 2 fresco id");
    let frame8_ops = mock.wait_until(Duration::from_secs(1), |ops| {
        ops.iter()
            .position(|o| {
                o.target_window_id == fwin2 && matches!(o.decoded, DecodedFrescoOp::SlotClear(_))
            })
            .is_some_and(|clear_idx| {
                ops[clear_idx + 1..].iter().any(|o| {
                    matches!(
                        o.decoded,
                        DecodedFrescoOp::WindowPresent(ref p) if p.window_id == fwin2
                    )
                })
            })
    });
    let f8_clear_idx = frame8_ops
        .iter()
        .position(|o| {
            o.target_window_id == fwin2 && matches!(o.decoded, DecodedFrescoOp::SlotClear(_))
        })
        .expect("Frame 8 must emit SlotClear on fwin2 before clear_ops");
    assert!(
        frame8_ops[f8_clear_idx + 1..].iter().any(|o| {
            matches!(
                o.decoded,
                DecodedFrescoOp::WindowPresent(ref p) if p.window_id == fwin2
            )
        }),
        "Frame 8 must emit WindowPresent for fwin2 after SlotClear before clear_ops"
    );

    out.clear();
    mock.clear_ops();
    send_frame_step(
        &mut bridge,
        2,
        1,
        9,
        640,
        480,
        FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN,
        &[over_blob],
        &[over_op],
        &mut out,
    )
    .expect("7th R8 upload must succeed after SlotClear reclamation");
    assert_eq!(
        bridge.texture_used_bytes(),
        5u64 * (MAX_BAND_BYTES as u64) + 25_000
    );
    let is_frame9_r8_slot = |o: &RecordedFrescoOp| {
        o.target_window_id == fwin2
            && matches!(
                o.decoded,
                DecodedFrescoOp::SlotSet(ref s)
                    if matches!(
                        s.kind,
                        SlotKind::Texture(desc)
                            if desc.format == TextureFormat::R8Unorm
                                && desc.width == 250
                                && desc.height == 100
                    )
            )
    };
    let frame9_ops = mock.wait_until(Duration::from_secs(1), |ops| {
        ops.iter().position(is_frame9_r8_slot).is_some_and(|set_idx| {
            ops[set_idx + 1..].iter().any(|o| {
                matches!(
                    o.decoded,
                    DecodedFrescoOp::WindowPresent(ref p) if p.window_id == fwin2
                )
            })
        })
    });
    let f9_set_idx = frame9_ops
        .iter()
        .position(is_frame9_r8_slot)
        .expect("7th R8 upload recovery frame must emit 250x100 R8Unorm SlotSet on fwin2");
    assert!(
        frame9_ops[f9_set_idx + 1..].iter().any(|o| {
            matches!(
                o.decoded,
                DecodedFrescoOp::WindowPresent(ref p) if p.window_id == fwin2
            )
        }),
        "7th R8 upload recovery frame must emit WindowPresent for fwin2 after 250x100 R8Unorm SlotSet"
    );

    // Hostile 0x001C (vanishing plane W < 1e-3) on Window 2 fails closed without harming Window 1.
    out.clear();
    mock.clear_ops();
    let mut bad_persp_payload = Vec::with_capacity(81);
    bad_persp_payload.extend_from_slice(&99u32.to_le_bytes()); // node_id
    bad_persp_payload.extend_from_slice(&1u32.to_le_bytes()); // slot_id
    for v in [1.0f32, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0005] {
        bad_persp_payload.extend_from_slice(&v.to_le_bytes());
    }
    for v in [0.0f32, 0.0, 1.0, 1.0] {
        bad_persp_payload.extend_from_slice(&v.to_le_bytes());
    }
    bad_persp_payload.extend_from_slice(&1.0f32.to_le_bytes());
    bad_persp_payload.push(0u8);
    bad_persp_payload.extend_from_slice(&[0u8; 16]);

    bridge
        .handle_guest_message(
            GuestMessage::Begin(FrameBegin {
                window: 2,
                epoch: 1,
                base: 9,
                version: 10,
                width: 640,
                height: 480,
                features: ALL_V2_PART3_FEATURES,
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .unwrap();
    let hostile_res = bridge.handle_guest_message(
        GuestMessage::Op(OpRecord {
            op: op::NODE_SET_TEXTURE_PERSP,
            payload: bad_persp_payload,
        }),
        &mem,
        Some(&mut out),
        Instant::now(),
    );
    assert!(matches!(
        hostile_res,
        Err(BridgeError::Wire(WireError::InvalidField(_)))
    ));
    assert!(!bridge.has_active_frame());
    assert!(
        out.is_empty(),
        "hostile vanishing-plane 0x001C must not emit Ack"
    );
    let hostile_leak = mock.snapshot_ops();
    assert!(
        !hostile_leak.iter().any(|o| matches!(
            o.decoded,
            DecodedFrescoOp::WindowPresent(_)
                | DecodedFrescoOp::WindowPresentDamage(_)
                | DecodedFrescoOp::SceneNodeTexturePersp { .. }
        )),
        "hostile vanishing-plane 0x001C must not leak presentation or SceneNodeTexturePersp ops to MockFrescod, got {hostile_leak:?}"
    );

    // Window 1 remains completely healthy after hostile Window 2 frame abort.
    mock.clear_ops();
    out.clear();
    send_frame_step(
        &mut bridge,
        1,
        1,
        3,
        800,
        600,
        ALL_V2_PART3_FEATURES,
        &[],
        &[SceneOp::NodeSetRectRounded {
            node_id: 90,
            z: 0,
            x: 0.0,
            y: 0.0,
            w: 800.0,
            h: 600.0,
            radius: 0.0,
            rgba: token("bg_canvas").light_srgb,
        }],
        &mut out,
    )
    .expect("Window 1 must remain healthy after Window 2 hostile op rejection");
    let ops_win1 = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert!(ops_win1.iter().any(|o| {
        o.target_window_id == fwin1 && matches!(o.decoded, DecodedFrescoOp::SceneNodeRect { .. })
    }));
}
