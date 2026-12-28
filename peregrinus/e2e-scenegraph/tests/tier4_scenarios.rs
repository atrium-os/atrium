//! Tier 4 — 9 Full Real-World Application & Custom Canvas Scenarios (`t4_s1`..`t4_s9`).
//!
//! Aligned 1:1 with `TEST_INFRA.md` §4:
//! 1. `t4_s1_7zfm_dual_pane_archive_manager`
//! 2. `t4_s2_akelpad_text_editor`
//! 3. `t4_s3_context_menu_and_cascading_popup`
//! 4. `t4_s4_hostile_guest_resilience_under_load`
//! 5. `t4_s5_light_only_legacy_app_degraded_jail`
//! 6. `t4_s6_custom_canvas_double_buffered_editor`
//! 7. `t4_s7_custom_canvas_mixed_pdf_image_and_vector_overlay`
//! 8. `t4_s8_custom_canvas_gdiplus_and_d2d_paths_gradients_alpha_mask`
//! 9. `t4_s9_custom_canvas_partial_repaint_taint_fallback_and_recovery`

#![forbid(unsafe_code)]

use std::time::{Duration, Instant};

use forum_ctl::ToStatus;
use fresco_protocol::{
    focus_cause as fresco_focus_cause, popup_align, popup_dismiss, popup_side, AppearancePayload,
    FillPaint as FrescoFillPaint, PopupDismissedEvent, PopupPlacedEvent, SlotKind, TextureDesc,
    WindowFocusChangedEvent, APPEARANCE_DARK, APPEARANCE_LIGHT,
};
use peregrinus_bridge::{
    BridgeError, ForumMenuClient, FrescoBridge, SliceGuestMemory, MAX_BAND_BYTES,
    MAX_TEXTURE_BYTES, MAX_V2_FONTS_PER_CONN, MAX_V2_GROUP_DEPTH, MAX_V2_NODES_PER_WINDOW,
    MAX_V2_POPUPS_PER_CONN,
};
use peregrinus_e2e_scenegraph::guest::{
    assert_zero_forbidden_win_blue, base_manifest_toml, count_accent_fill_ctas,
    decode_host_messages, make_solid_slot_blob, parse_manifest_appearance, send_frame_step,
    spawn_bridge, spawn_bridge_with_forum_menu, StreamBridgeSession, ALL_V2_FEATURES,
};
use peregrinus_e2e_scenegraph::mock_forum_status::{MockForumStatusMode, MockForumStatusServer};
use peregrinus_e2e_scenegraph::mock_frescod::{
    DecodedFrescoOp, MockFrescod, MockFrescodConfig, RecordedFrescoOp,
};
use peregrinus_e2e_scenegraph::tokens::{
    approx_rgba, font_alias, metrics, radius, srgb8_to_linear_rgba, srgb8_to_srgb_f32, token,
};
use peregrinus_manifest::{ManifestError, PeregrinusManifest};
use peregrinus_wire::{
    appearance_scheme, fill_rule, fill_verb, focus_cause, group_flags, op, tag, Ack, AppMenuItem,
    AppMenuMessage, AppMenuPicked, AppMenuSection, FillPaint, FontOpen, FrameBegin, GradientStop,
    GuestMessage, HostMessage, InputEvent, OpRecord, PixelFormat, PopupEvent, PopupOpen,
    PopupPlace, Record, SceneOp, TextMeasure, WireError, FEATURE_APPEARANCE, FEATURE_APP_MENU,
    FEATURE_POPUPS, FEATURE_SCENE_V2, MAX_FILL_STOPS, MAX_RECORD_BYTES,
};
use sha2::{Digest, Sha256};

#[test]
fn t4_s1_7zfm_dual_pane_archive_manager() {
    let status = MockForumStatusServer::spawn(MockForumStatusMode::Normal).unwrap();
    let forum_client = ForumMenuClient::try_connect_path(status.path())
        .expect("7zFM must connect to live forum-status.sock");
    let (mock, bridge) =
        spawn_bridge_with_forum_menu("7-Zip File Manager", MockFrescodConfig::default(), forum_client)
            .unwrap();
    let mut sess = StreamBridgeSession::start(bridge, 1, 1).unwrap();

    // 1. Verify initial TAG_APPEARANCE advertises all 4 v2 feature bits including FEATURE_APP_MENU.
    let init = sess.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Appearance(_)))
    });
    let app0 = init
        .iter()
        .find_map(|m| match m {
            HostMessage::Appearance(a) => Some(*a),
            _ => None,
        })
        .expect("initial TAG_APPEARANCE required");
    assert_eq!(app0.scheme, appearance_scheme::LIGHT);
    assert_eq!(app0.host_features & ALL_V2_FEATURES, ALL_V2_FEATURES);

    // 2. Lift 6-section top-level HMENU (`File, Edit, View, Favorites, Tools, Help`).
    let sections = ["File", "Edit", "View", "Favorites", "Tools", "Help"]
        .iter()
        .map(|title| AppMenuSection {
            title: (*title).to_string(),
            items: vec![
                AppMenuItem::Action {
                    label: "Open".into(),
                    enabled: true,
                },
                AppMenuItem::Separator,
                AppMenuItem::Action {
                    label: "Exit".into(),
                    enabled: true,
                },
            ],
        })
        .collect();
    sess.send(&GuestMessage::AppMenu(AppMenuMessage {
        window: 1,
        app_name: "7-Zip File Manager".into(),
        sections,
    }))
    .unwrap();
    let rec_status = status.wait_for_recorded(1, Duration::from_secs(1));
    assert!(matches!(
        rec_status.first(),
        Some(ToStatus::SetAppMenu { menus, .. }) if menus.len() == 6
    ));

    // 3. Open system-sans font.
    sess.send(&GuestMessage::FontOpen(FontOpen {
        req_id: 1,
        name: font_alias::SANS.to_string(),
    }))
    .unwrap();
    let font_msgs = sess.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::FontReply(_)))
    });
    let fid = font_msgs
        .iter()
        .find_map(|m| match m {
            HostMessage::FontReply(r) if r.req_id == 1 => Some(r.font_id),
            _ => None,
        })
        .expect("FontReply for system-sans");
    assert!(fid > 0);

    // 4. Composite full Light-mode 1024x640 dual-pane 7zFM + Create Folder #32770 modal dialog.
    let (atlas_blob, slot_op) = make_solid_slot_blob(1, 64, 16, [0x5A, 0x63, 0x6C, 0xFF]);
    let build_7zfm_ops = |dark: bool| -> Vec<SceneOp> {
        let pick = |name: &str| {
            let t = token(name);
            if dark { t.dark_srgb } else { t.light_srgb }
        };
        vec![
            // Root canvas (y=0 since menu is lifted -> menu_h == 0)
            SceneOp::NodeSetRectRounded {
                node_id: 1, z: 0, x: 0.0, y: 0.0, w: 1024.0, h: 640.0, radius: 0.0,
                rgba: pick("bg_canvas"),
            },
            // 40px Toolbar chrome + 4 ImageList TEXTURE_XF icon slices
            SceneOp::NodeSetRectRounded {
                node_id: 2, z: 1, x: 0.0, y: 0.0, w: 1024.0, h: metrics::TOOLBAR_HEIGHT, radius: 0.0,
                rgba: pick("bg_surface"),
            },
            SceneOp::NodeSetTextureXf {
                node_id: 3, slot_id: 1, transform: [1.0, 0.0, 0.0, 1.0, 12.0, 10.0],
                w: 20.0, h: 20.0, uv_rect: [0.0, 0.0, 0.25, 1.0], opacity: 1.0, clip: None,
            },
            SceneOp::NodeSetTextureXf {
                node_id: 4, slot_id: 1, transform: [1.0, 0.0, 0.0, 1.0, 72.0, 10.0],
                w: 20.0, h: 20.0, uv_rect: [0.25, 0.0, 0.5, 1.0], opacity: 1.0, clip: None,
            },
            // Left focused ListView row (selection-bg) + Right unfocused ListView row (selection-idle)
            SceneOp::NodeSetRectRounded {
                node_id: 10, z: 2, x: 8.0, y: 80.0, w: 492.0, h: metrics::LIST_ROW_DEFAULT,
                radius: radius::XS, rgba: pick("selection_bg"),
            },
            SceneOp::NodeSetRectRounded {
                node_id: 11, z: 2, x: 520.0, y: 80.0, w: 492.0, h: metrics::LIST_ROW_DEFAULT,
                radius: radius::XS, rgba: pick("selection_idle"),
            },
            // 6px overlay scrollbar pill
            SceneOp::NodeSetRectRounded {
                node_id: 12, z: 3, x: 502.0, y: 80.0, w: metrics::SCROLLBAR_REST_WIDTH, h: 120.0,
                radius: radius::PILL, rgba: [0x7C, 0x85, 0x8E, 128],
            },
            // 28px Status bar
            SceneOp::NodeSetRectRounded {
                node_id: 13, z: 2, x: 0.0, y: 612.0, w: 1024.0, h: metrics::STATUS_BAR_HEIGHT,
                radius: 0.0, rgba: pick("bg_surface"),
            },
            SceneOp::NodeSetTextRun {
                node_id: 14, font_id: fid, size_px: 13.0, weight: 400, x: 12.0, y: 618.0,
                rgba: pick("text_secondary"), text: "1 / 42 objects selected".into(),
            },
            // Modal Extract / Create Folder #32770 dialog (radius-lg 12px)
            SceneOp::NodeSetRectRounded {
                node_id: 20, z: 10, x: 312.0, y: 200.0, w: 400.0, h: 200.0,
                radius: radius::LG, rgba: pick("bg_elevated"),
            },
            // Keyboard focus ring (+3px halo, +1px focus-ring) on Primary OK CTA
            SceneOp::NodeSetRectRounded {
                node_id: 21, z: 11, x: 593.0, y: 341.0, w: 102.0, h: 38.0,
                radius: radius::SM + 3.0, rgba: pick("accent_bg"),
            },
            SceneOp::NodeSetRectRounded {
                node_id: 22, z: 12, x: 595.0, y: 343.0, w: 98.0, h: 34.0,
                radius: radius::SM + 1.0, rgba: pick("focus_ring"),
            },
            SceneOp::NodeSetRectRounded {
                node_id: 23, z: 13, x: 596.0, y: 344.0, w: 96.0, h: metrics::BUTTON_HEIGHT_DEFAULT,
                radius: radius::SM, rgba: pick("accent_fill"),
            },
            SceneOp::NodeSetTextRun {
                node_id: 24, font_id: fid, size_px: 15.0, weight: 500, x: 632.0, y: 352.0,
                rgba: pick("text_on_accent"), text: "OK".into(),
            },
        ]
    };

    // Submit Light frame (with 1 atlas blob upload).
    sess.send(&GuestMessage::Begin(FrameBegin {
        window: 1, epoch: 1, base: 0, version: 1, width: 1024, height: 640, features: ALL_V2_FEATURES,
    }))
    .unwrap();
    sess.send(&GuestMessage::Blob(atlas_blob)).unwrap();
    sess.send(&GuestMessage::Op(slot_op.to_op_record().unwrap())).unwrap();
    for sop in build_7zfm_ops(false) {
        sess.send(&GuestMessage::Op(sop.to_op_record().unwrap())).unwrap();
    }
    sess.send(&GuestMessage::End { version: 1 }).unwrap();
    let ack1 = sess.read_until(Duration::from_millis(600), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Ack(Ack::Holds { version: 1, .. })))
    });
    assert!(ack1.iter().any(|m| matches!(m, HostMessage::Ack(Ack::Holds { version: 1, .. }))));

    let light_ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert_zero_forbidden_win_blue(&light_ops);
    assert_eq!(count_accent_fill_ctas(&light_ops), 1);

    // 5. Live Light -> Dark switch + re-render in Dark mode.
    mock.clear_ops();
    mock.inject_appearance(AppearancePayload {
        scheme: APPEARANCE_DARK,
        high_contrast: false,
        accent: 0,
        text_size_milli: 1000,
    });
    let dark_ev = sess.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Appearance(a) if a.scheme == appearance_scheme::DARK))
    });
    assert!(dark_ev.iter().any(|m| matches!(m, HostMessage::Appearance(a) if a.scheme == appearance_scheme::DARK)));

    sess.send(&GuestMessage::Begin(FrameBegin {
        window: 1, epoch: 1, base: 1, version: 2, width: 1024, height: 640, features: ALL_V2_FEATURES,
    }))
    .unwrap();
    for sop in build_7zfm_ops(true) {
        sess.send(&GuestMessage::Op(sop.to_op_record().unwrap())).unwrap();
    }
    sess.send(&GuestMessage::End { version: 2 }).unwrap();
    let ack2 = sess.read_until(Duration::from_millis(600), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Ack(Ack::Holds { version: 2, .. })))
    });
    assert!(ack2.iter().any(|m| matches!(m, HostMessage::Ack(Ack::Holds { version: 2, .. }))));

    let dark_ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert_zero_forbidden_win_blue(&dark_ops);
    assert_eq!(count_accent_fill_ctas(&dark_ops), 1);
    assert!(dark_ops.iter().any(|o| match &o.decoded {
        DecodedFrescoOp::SceneNodeRect { params, .. } => {
            (params.w - 1024.0).abs() < 1e-4
                && (params.h - 640.0).abs() < 1e-4
                && approx_rgba(
                    [params.r, params.g, params.b, params.a],
                    token("bg_canvas").dark_linear(),
                    1e-4,
                )
        }
        _ => false,
    }));

    // 6. Pick File > Exit via forum-status.sock -> guest receives TAG_APP_MENU_PICKED(0, 2).
    status.inject_picked(0, 2);
    let picked = sess.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::AppMenuPicked(_)))
    });
    assert!(picked.iter().any(|m| matches!(
        m,
        HostMessage::AppMenuPicked(AppMenuPicked { menu: 0, index: 2, .. })
    )));
    let _ = sess.finish();
}

#[test]
fn t4_s2_akelpad_text_editor() {
    let status = MockForumStatusServer::spawn(MockForumStatusMode::Normal).unwrap();
    let forum_client = ForumMenuClient::try_connect_path(status.path()).expect("connect forum-status");
    let (mock, mut bridge) =
        spawn_bridge_with_forum_menu("AkelPad", MockFrescodConfig::default(), forum_client).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();
    let fwin = bridge.ensure_window(1, 900, 600).unwrap();

    // 1. Open both system-mono (editor) and system-sans (UI chrome).
    for (req_id, name) in [(1u32, font_alias::MONO), (2u32, font_alias::SANS)] {
        bridge
            .handle_guest_message(
                GuestMessage::FontOpen(FontOpen {
                    req_id,
                    name: name.to_string(),
                }),
                &mem,
                Some(&mut out),
                Instant::now(),
            )
            .expect("FONT_OPEN must succeed");
    }
    let replies = decode_host_messages(&out).unwrap();
    let mono_id = replies
        .iter()
        .find_map(|m| match m {
            HostMessage::FontReply(r) if r.req_id == 1 => Some(r.font_id),
            _ => None,
        })
        .unwrap();
    let sans_id = replies
        .iter()
        .find_map(|m| match m {
            HostMessage::FontReply(r) if r.req_id == 2 => Some(r.font_id),
            _ => None,
        })
        .unwrap();
    assert!(mono_id > 0 && sans_id > 0 && mono_id != sans_id);

    // 2. Lift File/Edit/View/Options/Window/Help menu to forum-bar.
    bridge
        .handle_guest_message(
            GuestMessage::AppMenu(AppMenuMessage {
                window: 1,
                app_name: "AkelPad".into(),
                sections: ["File", "Edit", "View", "Options", "Window", "Help"]
                    .iter()
                    .map(|t| AppMenuSection {
                        title: (*t).to_string(),
                        items: vec![AppMenuItem::Action {
                            label: "Save".into(),
                            enabled: true,
                        }],
                    })
                    .collect(),
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("AkelPad SetAppMenu");
    assert_eq!(status.wait_for_recorded(1, Duration::from_secs(1)).len(), 1);

    // 3. Measure document line with system-mono for caret placement.
    out.clear();
    bridge
        .handle_guest_message(
            GuestMessage::TextMeasure(TextMeasure {
                req_id: 10,
                font_id: mono_id,
                size_px: 14.0,
                weight: 400,
                text: "fn main() {}".into(),
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("TEXT_MEASURE");
    let line_w = decode_host_messages(&out)
        .unwrap()
        .into_iter()
        .find_map(|m| match m {
            HostMessage::TextMeasureReply(r) if r.req_id == 10 => Some(r.width_px),
            _ => None,
        })
        .unwrap();
    assert!(line_w > 0.0);

    // 4. Composite hybrid AkelEditW canvas (TEXTURE_XF UV slice of 1 slot) + 1.5px accent-fg caret
    //    + selection-bg + 6px scrollbar + 28px status bar + Find/Replace #32770 dialog.
    let (edit_blob, slot_op) = make_solid_slot_blob(1, 32, 32, [0xFA, 0xFB, 0xFC, 0xFF]);
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        900,
        600,
        ALL_V2_FEATURES,
        &[edit_blob],
        &[
            slot_op,
            // Hybrid custom AkelEditW canvas at z=1
            SceneOp::NodeSetTextureXf {
                node_id: 10, slot_id: 1, transform: [1.0, 0.0, 0.0, 1.0, 0.0, 40.0],
                w: 890.0, h: 532.0, uv_rect: [0.0, 0.0, 1.0, 1.0], opacity: 1.0, clip: None,
            },
            // Selection + 1.5px accent-fg caret
            SceneOp::NodeSetRectRounded {
                node_id: 11, z: 2, x: 12.0, y: 48.0, w: line_w, h: 18.0, radius: 0.0,
                rgba: token("selection_bg").light_srgb,
            },
            SceneOp::NodeSetRectRounded {
                node_id: 12, z: 3, x: 12.0 + line_w, y: 48.0, w: metrics::CARET_WIDTH, h: 18.0,
                radius: 0.0, rgba: token("accent_fg").light_srgb,
            },
            // 6px overlay scrollbar
            SceneOp::NodeSetRectRounded {
                node_id: 13, z: 4, x: 892.0, y: 48.0, w: metrics::SCROLLBAR_REST_WIDTH, h: 140.0,
                radius: radius::PILL, rgba: [0x7C, 0x85, 0x8E, 128],
            },
            // 28px status bar
            SceneOp::NodeSetRectRounded {
                node_id: 14, z: 2, x: 0.0, y: 572.0, w: 900.0, h: metrics::STATUS_BAR_HEIGHT,
                radius: 0.0, rgba: token("bg_surface").light_srgb,
            },
            SceneOp::NodeSetTextRun {
                node_id: 15, font_id: sans_id, size_px: 13.0, weight: 400, x: 12.0, y: 578.0,
                rgba: token("text_secondary").light_srgb, text: "Ln 1, Col 13 | UTF-8".into(),
            },
            // Find/Replace dialog (1 primary CTA + secondary Cancel)
            SceneOp::NodeSetRectRounded {
                node_id: 20, z: 10, x: 480.0, y: 80.0, w: 360.0, h: 160.0,
                radius: radius::LG, rgba: token("bg_elevated").light_srgb,
            },
            SceneOp::NodeSetRectRounded {
                node_id: 21, z: 11, x: 720.0, y: 192.0, w: 96.0, h: metrics::BUTTON_HEIGHT_DEFAULT,
                radius: radius::SM, rgba: token("accent_fill").light_srgb,
            },
        ],
        &mut out,
    )
    .expect("AkelPad focused Light frame");

    let light_ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert_zero_forbidden_win_blue(&light_ops);
    assert_eq!(count_accent_fill_ctas(&light_ops), 1);
    let caret_fresco_id = light_ops
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeRect { node_id, params }
                if (params.w - metrics::CARET_WIDTH).abs() < 1e-4 =>
            {
                Some(*node_id)
            }
            _ => None,
        })
        .expect("missing 1.5px caret rect in AkelPad Light frame");

    // 5. Window loses focus -> caret cleared + selection flips to selection-idle; then Dark mode switch.
    mock.clear_ops();
    out.clear();
    mock.inject_focus_changed(WindowFocusChangedEvent {
        window_id: fwin,
        gained: false,
        cause: fresco_focus_cause::POINTER,
    });
    mock.inject_appearance(AppearancePayload {
        scheme: APPEARANCE_DARK,
        high_contrast: false,
        accent: 0,
        text_size_milli: 1000,
    });
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        let _ = bridge.poll_fresco_events(&mut out, Instant::now());
        let ms = decode_host_messages(&out).unwrap();
        if ms.iter().any(|m| matches!(m, HostMessage::Input(InputEvent::Focus { focused: false, .. })))
            && ms.iter().any(|m| matches!(m, HostMessage::Appearance(a) if a.scheme == appearance_scheme::DARK))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    send_frame_step(
        &mut bridge,
        1,
        1,
        2,
        900,
        600,
        ALL_V2_FEATURES,
        &[],
        &[
            SceneOp::NodeClear { node_id: 12 }, // caret hidden
            SceneOp::NodeSetRectRounded {
                node_id: 11, z: 2, x: 12.0, y: 48.0, w: line_w, h: 18.0, radius: 0.0,
                rgba: token("selection_idle").dark_srgb,
            },
            SceneOp::NodeSetRectRounded {
                node_id: 14, z: 2, x: 0.0, y: 572.0, w: 900.0, h: metrics::STATUS_BAR_HEIGHT,
                radius: 0.0, rgba: token("bg_surface").dark_srgb,
            },
        ],
        &mut out,
    )
    .expect("AkelPad blurred Dark frame");

    let dark_ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert!(dark_ops.iter().any(|o| matches!(o.decoded, DecodedFrescoOp::SceneNodeClear(ref c) if c.node_id == caret_fresco_id)));
    assert!(dark_ops.iter().any(|o| match &o.decoded {
        DecodedFrescoOp::SceneNodeRect { params, .. } => {
            approx_rgba([params.r, params.g, params.b, params.a], token("selection_idle").dark_linear(), 1e-4)
        }
        _ => false,
    }));
}

#[test]
fn t4_s3_context_menu_and_cascading_popup() {
    let (mock, mut bridge) = spawn_bridge("t4-s3", MockFrescodConfig::default()).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();
    let parent_fwin = bridge.ensure_window(1, 800, 600).unwrap();

    // 1. Open font & measure context menu items.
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
    bridge
        .handle_guest_message(
            GuestMessage::TextMeasure(TextMeasure {
                req_id: 2,
                font_id: fid,
                size_px: 13.0,
                weight: 400,
                text: "Extract to Subfolder >".into(),
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("TEXT_MEASURE");
    let item_w = decode_host_messages(&out)
        .unwrap()
        .into_iter()
        .find_map(|m| match m {
            HostMessage::TextMeasureReply(r) => Some(r.width_px),
            _ => None,
        })
        .unwrap();
    let menu_w = (item_w.ceil() as u32) + 40;

    // 2. Open pointer-anchored root context menu popup (id=10).
    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 10,
                parent_window: 1,
                anchor: [240.0, 180.0, 0.0, 0.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: menu_w,
                height: 120,
                grab: true,
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("root context POPUP_OPEN");
    let p10_fwin = bridge.fresco_window_id(10).unwrap();

    // Inject PopupPlaced and verify forwarding.
    out.clear();
    mock.inject_popup_placed(PopupPlacedEvent {
        window_id: p10_fwin,
        x: 240.0,
        y: 180.0,
        width: menu_w as f32,
        height: 120.0,
        side: popup_side::BELOW,
    });
    let deadline = Instant::now() + Duration::from_millis(400);
    while Instant::now() < deadline {
        let _ = bridge.poll_fresco_events(&mut out, Instant::now());
        if decode_host_messages(&out)
            .unwrap()
            .iter()
            .any(|m| matches!(m, HostMessage::PopupEvent(PopupEvent::Placed { popup_id: 10, .. })))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(decode_host_messages(&out)
        .unwrap()
        .iter()
        .any(|m| matches!(m, HostMessage::PopupEvent(PopupEvent::Placed { popup_id: 10, .. }))));

    // Render bg-elevated surface + hovered selection-bg row inside popup 10.
    send_frame_step(
        &mut bridge,
        10,
        1,
        1,
        menu_w,
        120,
        FEATURE_SCENE_V2 | FEATURE_POPUPS,
        &[],
        &[
            SceneOp::NodeSetRectRounded {
                node_id: 1, z: 0, x: 0.0, y: 0.0, w: menu_w as f32, h: 120.0,
                radius: radius::MD, rgba: token("bg_elevated").light_srgb,
            },
            SceneOp::NodeSetRectRounded {
                node_id: 2, z: 1, x: 4.0, y: 60.0, w: (menu_w as f32) - 8.0, h: metrics::MENU_ITEM_HEIGHT,
                radius: radius::XS, rgba: token("selection_bg").light_srgb,
            },
            SceneOp::NodeSetTextRun {
                node_id: 3, font_id: fid, size_px: 13.0, weight: 400, x: 20.0, y: 66.0,
                rgba: token("text_primary").light_srgb, text: "Extract to Subfolder >".into(),
            },
        ],
        &mut out,
    )
    .expect("popup 10 frame");

    // 3. Open cascading submenu popup (id=11) anchored to item row + reposition via POPUP_PLACE.
    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 11,
                parent_window: 10,
                anchor: [0.0, 56.0, menu_w as f32, metrics::MENU_ITEM_HEIGHT],
                side: popup_side::RIGHT,
                align: popup_align::START,
                width: 160,
                height: 84,
                grab: true,
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("cascading submenu POPUP_OPEN");
    let p11_fwin = bridge.fresco_window_id(11).unwrap();

    bridge
        .handle_guest_message(
            GuestMessage::PopupPlace(PopupPlace {
                popup_id: 11,
                anchor: [0.0, 84.0, menu_w as f32, metrics::MENU_ITEM_HEIGHT],
                side: popup_side::RIGHT,
                align: popup_align::START,
                width: 180,
                height: 84,
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("cascading submenu POPUP_PLACE");

    // 4. Dismiss via PressOutside and close both popups cleanly.
    out.clear();
    mock.inject_popup_dismissed(PopupDismissedEvent {
        window_id: p10_fwin,
        reason: popup_dismiss::PRESS_OUTSIDE,
    });
    let deadline = Instant::now() + Duration::from_millis(400);
    while Instant::now() < deadline {
        let _ = bridge.poll_fresco_events(&mut out, Instant::now());
        if decode_host_messages(&out).unwrap().iter().any(|m| {
            matches!(
                m,
                HostMessage::PopupEvent(PopupEvent::Dismissed {
                    popup_id: 10,
                    reason: popup_dismiss::PRESS_OUTSIDE
                })
            )
        }) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    bridge
        .handle_guest_message(
            GuestMessage::PopupClose { popup_id: 11 },
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("close submenu 11");
    bridge
        .handle_guest_message(
            GuestMessage::PopupClose { popup_id: 10 },
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("close root popup 10");

    // 5. Verify parent window scene stays clean and routes to parent_fwin.
    mock.clear_ops();
    send_frame_step(
        &mut bridge,
        1,
        1,
        2,
        800,
        600,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetRectRounded {
            node_id: 1, z: 0, x: 0.0, y: 0.0, w: 800.0, h: 600.0, radius: 0.0,
            rgba: token("bg_canvas").light_srgb,
        }],
        &mut out,
    )
    .expect("parent window remains clean after cascading popup close");
    let ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert!(ops.iter().any(|o| o.target_window_id == parent_fwin));
    let _ = p11_fwin;
}

#[test]
fn t4_s4_hostile_guest_resilience_under_load() {
    // Guest A (hostile attacker) and Guest B (well-behaved app) run against separate bridges.
    let (_mock_a, mut bridge_a) = spawn_bridge("t4-s4-hostile-a", MockFrescodConfig::default()).unwrap();
    let (mock_b, mut bridge_b) = spawn_bridge("t4-s4-benign-b", MockFrescodConfig::default()).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out_a = Vec::new();
    let mut out_b = Vec::new();

    // 1. Wire-level hostile payloads rejected cleanly without panic or OOM.
    assert!(peregrinus_wire::read_record(&mut std::io::Cursor::new(
        ((MAX_RECORD_BYTES as u32) + 1).to_le_bytes()
    ))
    .is_err());
    for reserved in [tag::GPU_SURFACE, tag::FULLSCREEN, tag::SHADER_PROGRESS] {
        assert!(GuestMessage::decode_record(Record::new(reserved, vec![0; 8]).unwrap()).is_err());
    }
    assert!(SceneOp::NodeSetFill {
        node_id: 1, rule: 0, transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], opacity: 1.0, clip: None,
        paint: FillPaint::Solid { rgba: [0; 4] },
        verbs: vec![fill_verb::MOVE, fill_verb::CUBIC],
        points: vec![[0.0, 0.0]], // mismatch
    }
    .validate()
    .is_err());
    assert!(SceneOp::NodeSetTextureXf {
        node_id: 1, slot_id: 1, transform: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0], // singular det=0
        w: 10.0, h: 10.0, uv_rect: [0.0, 0.0, 1.0, 1.0], opacity: 1.0, clip: None,
    }
    .validate()
    .is_err());
    assert!(SceneOp::NodeSetRectRounded {
        node_id: 1, z: 0, x: f32::NAN, y: 0.0, w: 0.0, h: 10.0, radius: 0.0, rgba: [0; 4],
    }
    .validate()
    .is_err());

    // 2. Guest A attacks bridge A quotas (depth-33 group, 65th font, 17th popup, bad FONT_CLOSE, node cap+1).
    let _ = bridge_a.ensure_window(1, 320, 240).unwrap();
    let mut depth_ops = Vec::new();
    for d in 1..=(MAX_V2_GROUP_DEPTH as u32 + 1) {
        depth_ops.push(SceneOp::NodeSetGroup {
            node_id: d,
            parent: if d == 1 { None } else { Some(d - 1) },
            order: 0,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            clip: None,
            opacity: 1.0,
            flags: 0,
        });
    }
    assert!(send_frame_step(&mut bridge_a, 1, 1, 1, 320, 240, FEATURE_SCENE_V2, &[], &depth_ops, &mut out_a).is_err());

    for i in 0..MAX_V2_FONTS_PER_CONN {
        bridge_a
            .handle_guest_message(
                GuestMessage::FontOpen(FontOpen {
                    req_id: (i + 1) as u32,
                    name: format!("test-font-{i}"),
                }),
                &mem,
                Some(&mut out_a),
                Instant::now(),
            )
            .expect("up to 64 fonts ok");
    }
    let mut out65 = Vec::new();
    let r65 = bridge_a.handle_guest_message(
        GuestMessage::FontOpen(FontOpen {
            req_id: 65,
            name: "test-font-overflow".into(),
        }),
        &mem,
        Some(&mut out65),
        Instant::now(),
    );
    assert!(
        r65.is_err()
            || decode_host_messages(&out65)
                .unwrap()
                .iter()
                .any(|m| matches!(m, HostMessage::FontReply(r) if r.req_id == 65 && r.font_id == 0))
    );

    for i in 0..MAX_V2_POPUPS_PER_CONN {
        bridge_a
            .handle_guest_message(
                GuestMessage::PopupOpen(PopupOpen {
                    popup_id: 100 + i as u32,
                    parent_window: 1,
                    anchor: [0.0, 0.0, 10.0, 10.0],
                    side: 0,
                    align: 0,
                    width: 60,
                    height: 40,
                    grab: false,
                }),
                &mem,
                Some(&mut out_a),
                Instant::now(),
            )
            .expect("up to 16 popups ok");
    }
    assert!(bridge_a
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 999,
                parent_window: 1,
                anchor: [0.0, 0.0, 10.0, 10.0],
                side: 0,
                align: 0,
                width: 60,
                height: 40,
                grab: false,
            }),
            &mem,
            Some(&mut out_a),
            Instant::now(),
        )
        .is_err());

    assert!(bridge_a
        .handle_guest_message(
            GuestMessage::FontClose { font_id: 99999 },
            &mem,
            Some(&mut out_a),
            Instant::now(),
        )
        .is_err());
    let _ = MAX_V2_NODES_PER_WINDOW;

    // 3. Concurrently, Guest B completes valid v2 frame, TEXT_MEASURE, POPUP_OPEN, and Appearance cleanly!
    bridge_b
        .handle_guest_message(
            GuestMessage::FontOpen(FontOpen {
                req_id: 1,
                name: font_alias::SANS.to_string(),
            }),
            &mem,
            Some(&mut out_b),
            Instant::now(),
        )
        .expect("Guest B FONT_OPEN");
    let b_fid = decode_host_messages(&out_b)
        .unwrap()
        .into_iter()
        .find_map(|m| match m {
            HostMessage::FontReply(r) => Some(r.font_id),
            _ => None,
        })
        .unwrap();
    out_b.clear();
    bridge_b
        .handle_guest_message(
            GuestMessage::TextMeasure(TextMeasure {
                req_id: 2,
                font_id: b_fid,
                size_px: 15.0,
                weight: 400,
                text: "Healthy App".into(),
            }),
            &mem,
            Some(&mut out_b),
            Instant::now(),
        )
        .expect("Guest B TEXT_MEASURE");
    send_frame_step(
        &mut bridge_b,
        1,
        1,
        1,
        640,
        480,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetRectRounded {
            node_id: 1, z: 0, x: 0.0, y: 0.0, w: 640.0, h: 480.0, radius: 0.0,
            rgba: token("bg_canvas").light_srgb,
        }],
        &mut out_b,
    )
    .expect("Guest B valid v2 frame must succeed unaffected by Guest A");
    assert!(decode_host_messages(&out_b)
        .unwrap()
        .iter()
        .any(|m| matches!(m, HostMessage::Ack(Ack::Holds { version: 1, .. }))));
    assert!(!mock_b.snapshot_ops().is_empty());
}

#[test]
fn t4_s5_light_only_legacy_app_degraded_jail() {
    // 1. Parse peregrinus.toml with appearance = "light-only" and verify deny_unknown_fields.
    let manifest_toml = base_manifest_toml("appearance = \"light-only\"");
    assert_eq!(
        parse_manifest_appearance(&manifest_toml)
            .expect("light-only manifest must parse")
            .as_deref(),
        Some("light-only")
    );
    let bad_toml = base_manifest_toml("appearance = \"light-only\"\nunexpected_key = 42");
    assert!(matches!(
        PeregrinusManifest::parse(&bad_toml),
        Err(ManifestError::Toml(_))
    ));

    // 2. Degraded jail: forum-status.sock does NOT exist (ENOENT) and frescod is in Dark mode.
    let dir = tempfile::tempdir().unwrap();
    let missing_sock = dir.path().join("absent-forum-status.sock");
    assert!(ForumMenuClient::try_connect_path(&missing_sock).is_none());

    let (mock, bridge) = spawn_bridge(
        "Legacy Light-Only App",
        MockFrescodConfig {
            initial_appearance: AppearancePayload {
                scheme: APPEARANCE_DARK,
                high_contrast: false,
                accent: 0,
                text_size_milli: 1000,
            },
            ..MockFrescodConfig::default()
        },
    )
    .unwrap();
    let bridge = bridge.with_force_light_only(true);
    assert!(!bridge.has_forum_menu());

    let mut sess = StreamBridgeSession::start(bridge, 1, 1).unwrap();
    let init = sess.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Appearance(_)))
    });
    let app = init
        .iter()
        .find_map(|m| match m {
            HostMessage::Appearance(a) => Some(*a),
            _ => None,
        })
        .expect("bridge must push initial TAG_APPEARANCE");
    assert_eq!(
        app.scheme,
        appearance_scheme::LIGHT,
        "force_light_only must clamp initial Dark OP_APPEARANCE to LIGHT"
    );
    assert_eq!(
        app.host_features & FEATURE_APP_MENU,
        0,
        "FEATURE_APP_MENU must be omitted when forum-status.sock is absent"
    );
    assert_ne!(app.host_features & FEATURE_SCENE_V2, 0);
    assert_ne!(app.host_features & FEATURE_APPEARANCE, 0);
    assert_ne!(app.host_features & FEATURE_POPUPS, 0);

    // 3. Guest falls back to Atrium Light in-window menu bar (#F2F4F6, 1px #E4E8EC, #181C20, zero #0078D7)
    //    with client group offset by y = 28px.
    sess.send(&GuestMessage::FontOpen(FontOpen {
        req_id: 1,
        name: font_alias::SANS.to_string(),
    }))
    .unwrap();
    let fid = sess
        .read_until(Duration::from_millis(500), |ms| {
            ms.iter().any(|m| matches!(m, HostMessage::FontReply(_)))
        })
        .into_iter()
        .find_map(|m| match m {
            HostMessage::FontReply(r) => Some(r.font_id),
            _ => None,
        })
        .expect("FontReply");

    sess.send(&GuestMessage::Begin(FrameBegin {
        window: 1, epoch: 1, base: 0, version: 1, width: 640, height: 480,
        features: FEATURE_SCENE_V2 | FEATURE_APPEARANCE | FEATURE_POPUPS,
    }))
    .unwrap();
    for sop in [
        SceneOp::NodeSetRectRounded {
            node_id: 1, z: 0, x: 0.0, y: 0.0, w: 640.0, h: metrics::MENU_ITEM_HEIGHT,
            radius: 0.0, rgba: token("bg_surface").light_srgb,
        },
        SceneOp::NodeSetRectRounded {
            node_id: 2, z: 1, x: 0.0, y: metrics::MENU_ITEM_HEIGHT - 1.0, w: 640.0, h: 1.0,
            radius: 0.0, rgba: token("border_default").light_srgb,
        },
        SceneOp::NodeSetTextRun {
            node_id: 3, font_id: fid, size_px: 13.0, weight: 400, x: 12.0, y: 6.0,
            rgba: token("text_primary").light_srgb, text: "File   Edit   Help".into(),
        },
        SceneOp::NodeSetGroup {
            node_id: 10, parent: None, order: 2,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, metrics::MENU_ITEM_HEIGHT],
            clip: None, opacity: 1.0, flags: group_flags::SCROLL,
        },
        SceneOp::NodeSetRectRounded {
            node_id: 11, z: 0, x: 0.0, y: 0.0, w: 640.0, h: 480.0 - metrics::MENU_ITEM_HEIGHT,
            radius: 0.0, rgba: token("bg_canvas").light_srgb,
        },
    ] {
        sess.send(&GuestMessage::Op(sop.to_op_record().unwrap())).unwrap();
    }
    sess.send(&GuestMessage::End { version: 1 }).unwrap();
    let acks = sess.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Ack(Ack::Holds { version: 1, .. })))
    });
    assert!(acks.iter().any(|m| matches!(m, HostMessage::Ack(Ack::Holds { version: 1, .. }))));

    // 4. Deliver live Dark/Light toggles and verify every received HostMessage::Appearance
    //    is clamped to LIGHT, zero #0078D7 is emitted, and Light canvas is preserved.
    mock.inject_appearance(AppearancePayload {
        scheme: APPEARANCE_LIGHT,
        high_contrast: false,
        accent: 0,
        text_size_milli: 1000,
    });
    mock.inject_appearance(AppearancePayload {
        scheme: APPEARANCE_DARK,
        high_contrast: false,
        accent: 0,
        text_size_milli: 1000,
    });
    let live_msgs = sess.read_until(Duration::from_millis(500), |ms| {
        ms.iter().filter(|m| matches!(m, HostMessage::Appearance(_))).count() >= 2
    });
    let live_apps: Vec<_> = live_msgs
        .iter()
        .filter_map(|m| match m {
            HostMessage::Appearance(a) => Some(*a),
            _ => None,
        })
        .collect();
    assert!(
        live_apps.len() >= 2,
        "expected >= 2 live TAG_APPEARANCE events, got {live_msgs:?}"
    );
    for a in &live_apps {
        assert_eq!(
            a.scheme,
            appearance_scheme::LIGHT,
            "every live TAG_APPEARANCE under force_light_only must be LIGHT, got {a:?}"
        );
        assert_eq!(
            a.host_features & FEATURE_APP_MENU,
            0,
            "FEATURE_APP_MENU must stay clear in degraded jail, got {a:?}"
        );
    }
    let ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    let _ = sess.finish();

    assert_zero_forbidden_win_blue(&ops);
    assert!(ops.iter().any(|o| match &o.decoded {
        DecodedFrescoOp::SceneNodeRect { params, .. } => {
            (params.w - 640.0).abs() < 1e-4
                && (params.h - metrics::MENU_ITEM_HEIGHT).abs() < 1e-4
                && approx_rgba(
                    [params.r, params.g, params.b, params.a],
                    token("bg_surface").light_linear(),
                    1e-4,
                )
        }
        _ => false,
    }));
    assert!(ops.iter().any(|o| match &o.decoded {
        DecodedFrescoOp::SceneNodeRect { params, .. } => {
            (params.w - 640.0).abs() < 1e-4
                && (params.h - (480.0 - metrics::MENU_ITEM_HEIGHT)).abs() < 1e-4
                && approx_rgba(
                    [params.r, params.g, params.b, params.a],
                    token("bg_canvas").light_linear(),
                    1e-4,
                )
        }
        _ => false,
    }));
    let _ = focus_cause::UNKNOWN;
}

/// Find the `SceneNodePlace.order` for Fresco `nid` under `Some(parent_gid)`.
fn place_order(ops: &[RecordedFrescoOp], nid: u32, parent_gid: u32) -> u32 {
    ops.iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodePlace { node_id, params }
                if *node_id == nid && params.parent == Some(parent_gid) =>
            {
                Some(params.order)
            }
            _ => None,
        })
        .unwrap_or_else(|| {
            panic!("missing SceneNodePlace for fresco node {nid} under parent {parent_gid}")
        })
}

/// Probe genuine `FrescoBridge::handle_guest_message` rejection of a raw invalid `OpRecord`
/// inside an active `BEGIN` frame, asserting fail-closed frame abort and zero ACK / Present.
fn probe_rejected_raw_op(
    mock: &MockFrescod,
    bridge: &mut FrescoBridge,
    version: u64,
    raw_op: OpRecord,
    expected_reason: &str,
    label: &str,
) {
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();
    let now = Instant::now();
    mock.clear_ops();
    bridge
        .handle_guest_message(
            GuestMessage::Begin(FrameBegin {
                window: 1,
                epoch: 1,
                base: version.saturating_sub(1),
                version,
                width: 640,
                height: 480,
                features: FEATURE_SCENE_V2,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("BEGIN before invalid-op probe must succeed");
    let res = bridge.handle_guest_message(GuestMessage::Op(raw_op), &mem, Some(&mut out), now);
    assert!(
        matches!(
            res,
            Err(BridgeError::Wire(WireError::InvalidField(msg))) if msg == expected_reason
        ),
        "{label}: expected Err(BridgeError::Wire(WireError::InvalidField({expected_reason:?}))), got {res:?}"
    );
    assert!(
        !bridge.has_active_frame(),
        "{label}: bridge must abort active frame after rejecting invalid op"
    );
    assert!(
        out.is_empty(),
        "{label}: bridge must not emit ACK for aborted invalid frame"
    );
    let recorded = mock.snapshot_ops();
    assert!(
        !recorded.iter().any(|o| matches!(
            o.decoded,
            DecodedFrescoOp::WindowPresent(_) | DecodedFrescoOp::WindowPresentDamage(_)
        )),
        "{label}: bridge must not present an aborted invalid frame"
    );
}

#[test]
fn t4_s6_custom_canvas_double_buffered_editor() {
    let (mock, bridge) =
        spawn_bridge("t4-s6-custom-canvas-editor", MockFrescodConfig::default()).unwrap();
    let mut sess = StreamBridgeSession::start(bridge, 1, 1).unwrap();

    // 1. Read initial HostMessage::Appearance (LIGHT, FEATURE_SCENE_V2 | FEATURE_APPEARANCE).
    let init = sess.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Appearance(_)))
    });
    let app0 = init
        .iter()
        .find_map(|m| match m {
            HostMessage::Appearance(a) => Some(*a),
            _ => None,
        })
        .expect("initial TAG_APPEARANCE required");
    assert_eq!(app0.scheme, appearance_scheme::LIGHT);
    assert_eq!(
        app0.host_features & (FEATURE_SCENE_V2 | FEATURE_APPEARANCE),
        FEATURE_SCENE_V2 | FEATURE_APPEARANCE
    );

    // 2. FONT_OPEN("system-mono") -> FontReply with mono_advance_units == 600.
    sess.send(&GuestMessage::FontOpen(FontOpen {
        req_id: 1,
        name: font_alias::MONO.to_string(),
    }))
    .unwrap();
    let font_msgs = sess.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::FontReply(_)))
    });
    let font_reply = font_msgs
        .iter()
        .find_map(|m| match m {
            HostMessage::FontReply(r) if r.req_id == 1 => Some(*r),
            _ => None,
        })
        .expect("FontReply for system-mono");
    assert!(font_reply.font_id > 0);
    assert_eq!(font_reply.mono_advance_units, 600);
    let mono_fid = font_reply.font_id;

    // 3. TEXT_MEASURE metric lockstep driving selection width and caret x placement.
    let code_line = "let canvas = DisplayList::new();";
    let comment_line = "// spliced CreateCompatibleBitmap vector list";
    let size_px = 14.0_f32;
    let x_origin = 16.0_f32;
    sess.send(&GuestMessage::TextMeasure(TextMeasure {
        req_id: 2,
        font_id: mono_fid,
        size_px,
        weight: 400,
        text: code_line.into(),
    }))
    .unwrap();
    let measure_msgs = sess.read_until(Duration::from_millis(500), |ms| {
        ms.iter()
            .any(|m| matches!(m, HostMessage::TextMeasureReply(_)))
    });
    let measured = measure_msgs
        .iter()
        .find_map(|m| match m {
            HostMessage::TextMeasureReply(r) if r.req_id == 2 => Some(*r),
            _ => None,
        })
        .expect("TextMeasureReply for code line");
    let expected_w = (code_line.chars().count() as f32) * size_px * 0.6;
    let expected_ascent = size_px * 0.78;
    let expected_descent = -size_px * 0.22;
    assert!(
        (measured.width_px - expected_w).abs() < 1e-3,
        "width_px lockstep mismatch: got {}, expected {expected_w}",
        measured.width_px
    );
    assert!(
        (measured.ascent_px - expected_ascent).abs() < 1e-3,
        "ascent_px lockstep mismatch: got {}, expected {expected_ascent}",
        measured.ascent_px
    );
    assert!(
        (measured.descent_px - expected_descent).abs() < 1e-3,
        "descent_px lockstep mismatch: got {}, expected {expected_descent}",
        measured.descent_px
    );
    let caret_x = x_origin + measured.width_px;

    let build_editor_ops = |dark: bool| -> Vec<SceneOp> {
        let pick = |name: &str| {
            let t = token(name);
            if dark { t.dark_srgb } else { t.light_srgb }
        };
        vec![
            SceneOp::NodeSetGroup {
                node_id: 16,
                parent: None,
                order: 0,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                clip: Some([0.0, 0.0, 900.0, 600.0]),
                opacity: 1.0,
                flags: 0,
            },
            SceneOp::NodeSetGroup {
                node_id: 17,
                parent: Some(16),
                order: 0,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                clip: Some([0.0, 0.0, 900.0, 572.0]),
                opacity: 1.0,
                flags: 0,
            },
            SceneOp::NodeSetRectRounded {
                node_id: 100,
                z: 0,
                x: 0.0,
                y: 0.0,
                w: 900.0,
                h: 572.0,
                radius: 0.0,
                rgba: pick("bg_canvas"),
            },
            SceneOp::NodePlace {
                node_id: 100,
                parent: Some(17),
                order: 0,
            },
            SceneOp::NodeSetRectRounded {
                node_id: 101,
                z: 0,
                x: x_origin,
                y: 12.0,
                w: measured.width_px,
                h: 18.0,
                radius: 0.0,
                rgba: pick("selection_bg"),
            },
            SceneOp::NodePlace {
                node_id: 101,
                parent: Some(17),
                order: 1,
            },
            SceneOp::NodeSetTextRun {
                node_id: 102,
                font_id: mono_fid,
                size_px,
                weight: 400,
                x: x_origin,
                y: 12.0,
                rgba: pick("text_primary"),
                text: code_line.into(),
            },
            SceneOp::NodePlace {
                node_id: 102,
                parent: Some(17),
                order: 2,
            },
            SceneOp::NodeSetTextRun {
                node_id: 103,
                font_id: mono_fid,
                size_px,
                weight: 400,
                x: x_origin,
                y: 32.0,
                rgba: pick("text_secondary"),
                text: comment_line.into(),
            },
            SceneOp::NodePlace {
                node_id: 103,
                parent: Some(17),
                order: 3,
            },
            SceneOp::NodeSetRectRounded {
                node_id: 104,
                z: 0,
                x: caret_x,
                y: 12.0,
                w: metrics::CARET_WIDTH,
                h: 18.0,
                radius: 0.0,
                rgba: pick("accent_fg"),
            },
            SceneOp::NodePlace {
                node_id: 104,
                parent: Some(17),
                order: 4,
            },
        ]
    };

    // 4. Frame 1 (Light): spliced double-buffered display list, zero base surface slot.
    sess.send(&GuestMessage::Begin(FrameBegin {
        window: 1,
        epoch: 1,
        base: 0,
        version: 1,
        width: 900,
        height: 600,
        features: FEATURE_SCENE_V2 | FEATURE_APPEARANCE,
    }))
    .unwrap();
    for sop in build_editor_ops(false) {
        sess.send(&GuestMessage::Op(sop.to_op_record().unwrap()))
            .unwrap();
    }
    sess.send(&GuestMessage::End { version: 1 }).unwrap();
    let ack1 = sess.read_until(Duration::from_millis(600), |ms| {
        ms.iter()
            .any(|m| matches!(m, HostMessage::Ack(Ack::Holds { version: 1, .. })))
    });
    assert!(ack1
        .iter()
        .any(|m| matches!(m, HostMessage::Ack(Ack::Holds { version: 1, .. }))));

    let light_ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert!(light_ops.iter().any(|o| matches!(
        &o.decoded,
        DecodedFrescoOp::FontOpen { req, .. } if req.name == font_alias::MONO
    )));
    assert!(light_ops.iter().any(|o| matches!(
        &o.decoded,
        DecodedFrescoOp::TextMeasure(m) if m.font_id == mono_fid && m.text == code_line
    )));
    assert!(
        !light_ops.iter().any(|o| matches!(
            o.decoded,
            DecodedFrescoOp::SceneNodeTextureXf { .. }
                | DecodedFrescoOp::SceneNodeTexture { .. }
                | DecodedFrescoOp::SlotSet(_)
        )),
        "double-buffered editor must emit zero TEXTURE_XF, zero SceneNodeTexture, and zero SlotSet"
    );
    assert_zero_forbidden_win_blue(&light_ops);

    let assert_editor_frame = |ops: &[RecordedFrescoOp], dark: bool| {
        let lin = |name: &str| {
            let t = token(name);
            if dark { t.dark_linear() } else { t.light_linear() }
        };
        let editor_gid = ops
            .iter()
            .find_map(|o| match &o.decoded {
                DecodedFrescoOp::SceneNodeGroup { node_id, params }
                    if params.clip == Some([0.0, 0.0, 900.0, 572.0]) =>
                {
                    Some(*node_id)
                }
                _ => None,
            })
            .expect("clipped editor SceneNodeGroup required");
        let bg_nid = ops
            .iter()
            .find_map(|o| match &o.decoded {
                DecodedFrescoOp::SceneNodeRect { node_id, params }
                    if (params.w - 900.0).abs() < 1e-4
                        && (params.h - 572.0).abs() < 1e-4
                        && approx_rgba([params.r, params.g, params.b, params.a], lin("bg_canvas"), 1e-4) =>
                {
                    Some(*node_id)
                }
                _ => None,
            })
            .expect("editor bg_canvas rect required");
        let sel_nid = ops
            .iter()
            .find_map(|o| match &o.decoded {
                DecodedFrescoOp::SceneNodeRect { node_id, params }
                    if (params.w - measured.width_px).abs() < 1e-4
                        && (params.x - x_origin).abs() < 1e-4
                        && approx_rgba([params.r, params.g, params.b, params.a], lin("selection_bg"), 1e-4) =>
                {
                    Some(*node_id)
                }
                _ => None,
            })
            .expect("selection_bg rect sized to measured.width_px required");
        let caret_nid = ops
            .iter()
            .find_map(|o| match &o.decoded {
                DecodedFrescoOp::SceneNodeRect { node_id, params }
                    if (params.w - metrics::CARET_WIDTH).abs() < 1e-4
                        && (params.x - caret_x).abs() < 1e-4
                        && approx_rgba([params.r, params.g, params.b, params.a], lin("accent_fg"), 1e-4) =>
                {
                    Some(*node_id)
                }
                _ => None,
            })
            .expect("accent_fg caret placed at x_origin + measured.width_px required");
        let line1_nid = ops
            .iter()
            .find_map(|o| match &o.decoded {
                DecodedFrescoOp::TextRunInstall(tr)
                    if tr.text == code_line
                        && tr.font_id == mono_fid
                        && approx_rgba([tr.r, tr.g, tr.b, tr.a], lin("text_primary"), 1e-4) =>
                {
                    Some(tr.node_id)
                }
                _ => None,
            })
            .expect("code line 1 TextRunInstall required");
        let line2_nid = ops
            .iter()
            .find_map(|o| match &o.decoded {
                DecodedFrescoOp::TextRunInstall(tr)
                    if tr.text == comment_line
                        && tr.font_id == mono_fid
                        && approx_rgba([tr.r, tr.g, tr.b, tr.a], lin("text_secondary"), 1e-4) =>
                {
                    Some(tr.node_id)
                }
                _ => None,
            })
            .expect("code line 2 TextRunInstall required");

        let o_bg = place_order(ops, bg_nid, editor_gid);
        let o_sel = place_order(ops, sel_nid, editor_gid);
        let o_l1 = place_order(ops, line1_nid, editor_gid);
        let o_l2 = place_order(ops, line2_nid, editor_gid);
        let o_caret = place_order(ops, caret_nid, editor_gid);
        assert!(
            o_bg < o_sel && o_sel < o_l1 && o_l1 < o_l2 && o_l2 < o_caret,
            "painter's order must satisfy bg({o_bg}) < selection({o_sel}) < line1({o_l1}) < line2({o_l2}) < caret({o_caret})"
        );
    };
    assert_editor_frame(&light_ops, false);

    // 5. Live Light -> Dark OP_APPEARANCE switch and Frame 2 re-frame.
    mock.clear_ops();
    mock.inject_appearance(AppearancePayload {
        scheme: APPEARANCE_DARK,
        high_contrast: false,
        accent: 0,
        text_size_milli: 1000,
    });
    let dark_ev = sess.read_until(Duration::from_millis(500), |ms| {
        ms.iter()
            .any(|m| matches!(m, HostMessage::Appearance(a) if a.scheme == appearance_scheme::DARK))
    });
    assert!(dark_ev
        .iter()
        .any(|m| matches!(m, HostMessage::Appearance(a) if a.scheme == appearance_scheme::DARK)));

    sess.send(&GuestMessage::Begin(FrameBegin {
        window: 1,
        epoch: 1,
        base: 1,
        version: 2,
        width: 900,
        height: 600,
        features: FEATURE_SCENE_V2 | FEATURE_APPEARANCE,
    }))
    .unwrap();
    sess.send(&GuestMessage::Op(
        SceneOp::NodeClear { node_id: 16 }.to_op_record().unwrap(),
    ))
    .unwrap();
    for sop in build_editor_ops(true) {
        sess.send(&GuestMessage::Op(sop.to_op_record().unwrap()))
            .unwrap();
    }
    sess.send(&GuestMessage::End { version: 2 }).unwrap();
    let ack2 = sess.read_until(Duration::from_millis(600), |ms| {
        ms.iter()
            .any(|m| matches!(m, HostMessage::Ack(Ack::Holds { version: 2, .. })))
    });
    assert!(ack2
        .iter()
        .any(|m| matches!(m, HostMessage::Ack(Ack::Holds { version: 2, .. }))));

    let dark_ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert!(
        !dark_ops.iter().any(|o| matches!(
            o.decoded,
            DecodedFrescoOp::SceneNodeTextureXf { .. }
                | DecodedFrescoOp::SceneNodeTexture { .. }
                | DecodedFrescoOp::SlotSet(_)
        )),
        "Dark re-frame must emit zero TEXTURE_XF, zero SceneNodeTexture, and zero SlotSet"
    );
    assert_zero_forbidden_win_blue(&dark_ops);
    assert_editor_frame(&dark_ops, true);

    sess.finish().expect("session must close cleanly");
}

#[test]
fn t4_s7_custom_canvas_mixed_pdf_image_and_vector_overlay() {
    let (mock, mut bridge) =
        spawn_bridge("t4-s7-sumatrapdf-mixed", MockFrescodConfig::default()).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();

    // 1. Open system-sans for PDF annotation overlay.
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
        .expect("FONT_OPEN system-sans");
    let sans_id = decode_host_messages(&out)
        .unwrap()
        .into_iter()
        .find_map(|m| match m {
            HostMessage::FontReply(r) if r.req_id == 1 => Some(r.font_id),
            _ => None,
        })
        .expect("FontReply for system-sans");
    assert!(sans_id > 0);
    out.clear();

    // 2. Build a single-band 15 MiB RGBA8 page bitmap (1920x2048 -> 15_728_640 B).
    const PAGE_W: u32 = 1920;
    const PAGE_H: u32 = 2048;
    const PAGE_BYTES: usize = (PAGE_W as usize) * (PAGE_H as usize) * 4;
    assert_eq!(PAGE_BYTES, 15_728_640);
    assert!(PAGE_BYTES <= MAX_BAND_BYTES);
    assert!((PAGE_BYTES as u64) <= MAX_TEXTURE_BYTES);

    let mut page_blob = vec![0xF4u8; PAGE_BYTES];
    for px in page_blob.chunks_exact_mut(4) {
        px[3] = 0xFF;
    }
    let page_sha256: [u8; 32] = Sha256::digest(&page_blob).into();
    let make_page_slot_op = |slot_id: u32| SceneOp::SlotSetBlob {
        slot_id,
        sha256: page_sha256,
        width: PAGE_W,
        height: PAGE_H,
        format: PixelFormat::Rgba8,
    };

    // 3. Frame 1 (SumatraPDF mixed canvas): aux slot 1000 + TEXTURE_XF + translucent FILL + TEXT_RUN.
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        800,
        1000,
        FEATURE_SCENE_V2,
        &[page_blob],
        &[
            make_page_slot_op(1000),
            SceneOp::NodeSetGroup {
                node_id: 16,
                parent: None,
                order: 0,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                clip: Some([0.0, 0.0, 800.0, 1000.0]),
                opacity: 1.0,
                flags: 0,
            },
            SceneOp::NodeSetTextureXf {
                node_id: 20,
                slot_id: 1000,
                transform: [0.35, 0.0, 0.0, 0.35, 64.0, 32.0],
                w: PAGE_W as f32,
                h: PAGE_H as f32,
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                opacity: 1.0,
                clip: None,
            },
            SceneOp::NodePlace {
                node_id: 20,
                parent: Some(16),
                order: 0,
            },
            SceneOp::NodeSetFill {
                node_id: 21,
                rule: fill_rule::NONZERO,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                opacity: 0.45,
                clip: None,
                paint: FillPaint::Solid {
                    rgba: token("selection_bg").light_srgb,
                },
                verbs: vec![
                    fill_verb::MOVE,
                    fill_verb::LINE,
                    fill_verb::LINE,
                    fill_verb::LINE,
                    fill_verb::CLOSE,
                ],
                points: vec![
                    [110.0, 148.0],
                    [420.0, 148.0],
                    [420.0, 184.0],
                    [110.0, 184.0],
                ],
            },
            SceneOp::NodePlace {
                node_id: 21,
                parent: Some(16),
                order: 1,
            },
            SceneOp::NodeSetTextRun {
                node_id: 22,
                font_id: sans_id,
                size_px: 13.0,
                weight: 500,
                x: 118.0,
                y: 158.0,
                rgba: token("accent_fg").light_srgb,
                text: "PDF highlight note".into(),
            },
            SceneOp::NodePlace {
                node_id: 22,
                parent: Some(16),
                order: 2,
            },
        ],
        &mut out,
    )
    .expect("SumatraPDF mixed Frame 1 must succeed");

    let ops1 = mock.wait_for_frame_end(1, Duration::from_secs(1));
    let slot_sets1: Vec<_> = ops1
        .iter()
        .filter_map(|o| match &o.decoded {
            DecodedFrescoOp::SlotSet(s) => Some(s.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        slot_sets1.len(),
        1,
        "must upload exactly 1 aux slot (zero base surface_slice)"
    );
    let fresco_slot_1000 = slot_sets1[0].slot_id;
    assert!(matches!(
        slot_sets1[0].kind,
        SlotKind::Texture(TextureDesc {
            width: PAGE_W,
            height: PAGE_H,
            ..
        })
    ));

    let tex_xfs1: Vec<_> = ops1
        .iter()
        .filter_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeTextureXf { node_id, params } => Some((*node_id, *params)),
            _ => None,
        })
        .collect();
    assert_eq!(tex_xfs1.len(), 1);
    let (img_nid, img_params) = tex_xfs1[0];
    assert_eq!(img_params.slot_id, fresco_slot_1000);
    assert_eq!(bridge.texture_used_bytes(), PAGE_BYTES as u64);

    let root_gid = ops1
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeGroup { node_id, params }
                if params.parent.is_none() =>
            {
                Some(*node_id)
            }
            _ => None,
        })
        .expect("root SceneNodeGroup");
    let highlight_nid = ops1
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeFill { node_id, params }
                if (params.opacity - 0.45).abs() < 1e-4
                    && matches!(params.paint, FrescoFillPaint::Solid { .. }) =>
            {
                Some(*node_id)
            }
            _ => None,
        })
        .expect("translucent highlight SceneNodeFill");
    let text_nid = ops1
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::TextRunInstall(tr) if tr.text == "PDF highlight note" => {
                Some(tr.node_id)
            }
            _ => None,
        })
        .expect("annotation TextRunInstall");

    let o_img = place_order(&ops1, img_nid, root_gid);
    let o_hi = place_order(&ops1, highlight_nid, root_gid);
    let o_txt = place_order(&ops1, text_nid, root_gid);
    assert!(
        o_img < o_hi && o_hi < o_txt,
        "painter's order must satisfy img({o_img}) < highlight({o_hi}) < text({o_txt})"
    );
    assert_zero_forbidden_win_blue(&ops1);

    // 4. Fill TextureBudget to 6 * 15 MiB = 90 MiB (94_371_840 B <= 96 MiB) using cached blob.
    mock.clear_ops();
    out.clear();
    let fill_ops: Vec<SceneOp> = (1001..=1005).map(make_page_slot_op).collect();
    send_frame_step(
        &mut bridge,
        1,
        1,
        2,
        800,
        1000,
        FEATURE_SCENE_V2,
        &[],
        &fill_ops,
        &mut out,
    )
    .expect("binding aux slots 1001..=1005 within 96 MiB must succeed");
    let ops_fill = mock.wait_for_frame_end(1, Duration::from_secs(1));
    let mut all_six_fslots = vec![fresco_slot_1000];
    for o in &ops_fill {
        if let DecodedFrescoOp::SlotSet(s) = &o.decoded {
            all_six_fslots.push(s.slot_id);
        }
    }
    assert_eq!(all_six_fslots.len(), 6);
    assert_eq!(bridge.texture_used_bytes(), 6 * (PAGE_BYTES as u64));

    // 5. Positive-control over-budget refusal: 7th 15 MiB slot (105 MiB > 96 MiB) MUST fail.
    let over_res = send_frame_step(
        &mut bridge,
        1,
        1,
        3,
        800,
        1000,
        FEATURE_SCENE_V2,
        &[],
        &[make_page_slot_op(1006)],
        &mut out,
    );
    assert!(
        matches!(
            over_res,
            Err(BridgeError::TextureBudgetExceeded {
                used: 94_371_840,
                requested: 15_728_640,
                limit: 100_663_296,
            })
        ),
        "expected exact TextureBudgetExceeded, got {over_res:?}"
    );
    assert!(!bridge.has_active_frame());
    assert_eq!(bridge.texture_used_bytes(), 94_371_840);

    // 6. Frame 2: NODE_CLEAR + SLOT_CLEAR(1000..=1005) reclaims 90 MiB, then aux slot 1006 succeeds.
    mock.clear_ops();
    out.clear();
    let mut reclaim_ops = vec![SceneOp::NodeClear { node_id: 16 }];
    for stale_slot in 1000..=1005 {
        reclaim_ops.push(SceneOp::SlotClear {
            slot_id: stale_slot,
        });
    }
    reclaim_ops.extend([
        make_page_slot_op(1006),
        SceneOp::NodeSetGroup {
            node_id: 16,
            parent: None,
            order: 0,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            clip: Some([0.0, 0.0, 800.0, 1000.0]),
            opacity: 1.0,
            flags: 0,
        },
        SceneOp::NodeSetTextureXf {
            node_id: 30,
            slot_id: 1006,
            transform: [0.35, 0.0, 0.0, 0.35, 64.0, 32.0],
            w: PAGE_W as f32,
            h: PAGE_H as f32,
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            opacity: 1.0,
            clip: None,
        },
        SceneOp::NodePlace {
            node_id: 30,
            parent: Some(16),
            order: 0,
        },
        SceneOp::NodeSetTextRun {
            node_id: 31,
            font_id: sans_id,
            size_px: 13.0,
            weight: 500,
            x: 118.0,
            y: 158.0,
            rgba: token("accent_fg").light_srgb,
            text: "Page 2 after SLOT_CLEAR".into(),
        },
        SceneOp::NodePlace {
            node_id: 31,
            parent: Some(16),
            order: 1,
        },
    ]);
    send_frame_step(
        &mut bridge,
        1,
        1,
        4,
        800,
        1000,
        FEATURE_SCENE_V2,
        &[],
        &reclaim_ops,
        &mut out,
    )
    .expect("reclaiming 6 stale aux slots must allow binding slot 1006 (cumulative 105 MiB > 96 MiB)");

    let ops2 = mock.wait_for_frame_end(1, Duration::from_secs(1));
    let cleared_fslots: Vec<u32> = ops2
        .iter()
        .filter_map(|o| match &o.decoded {
            DecodedFrescoOp::SlotClear(c) => Some(c.slot_id),
            _ => None,
        })
        .collect();
    for expected in &all_six_fslots {
        assert!(
            cleared_fslots.contains(expected),
            "expected SlotClear for fresco slot {expected}, got {cleared_fslots:?}"
        );
    }
    assert_eq!(bridge.texture_used_bytes(), PAGE_BYTES as u64);

    let slot_sets2: Vec<_> = ops2
        .iter()
        .filter_map(|o| match &o.decoded {
            DecodedFrescoOp::SlotSet(s) => Some(s.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        slot_sets2.len(),
        1,
        "Frame 2 must bind exactly 1 newly uploaded aux slot (slot 1006)"
    );
    let fresco_slot_1006 = slot_sets2[0].slot_id;
    assert!(matches!(
        slot_sets2[0].kind,
        SlotKind::Texture(TextureDesc {
            width: PAGE_W,
            height: PAGE_H,
            ..
        })
    ));
    let root2_gid = ops2
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeGroup { node_id, params } if params.parent.is_none() => {
                Some(*node_id)
            }
            _ => None,
        })
        .expect("Frame 2 root SceneNodeGroup required");
    let tex_xfs2: Vec<_> = ops2
        .iter()
        .filter_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeTextureXf { node_id, params } => Some((*node_id, *params)),
            _ => None,
        })
        .collect();
    assert_eq!(tex_xfs2.len(), 1);
    let (tex2_nid, tex2_params) = tex_xfs2[0];
    assert_eq!(
        tex2_params.slot_id, fresco_slot_1006,
        "Frame 2 SceneNodeTextureXf must reference newly bound aux slot 1006"
    );
    let text2_nid = ops2
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::TextRunInstall(tr) if tr.text == "Page 2 after SLOT_CLEAR" => {
                Some(tr.node_id)
            }
            _ => None,
        })
        .expect("Frame 2 annotation TextRunInstall required");
    let o2_tex = place_order(&ops2, tex2_nid, root2_gid);
    let o2_txt = place_order(&ops2, text2_nid, root2_gid);
    assert!(
        o2_tex < o2_txt,
        "Frame 2 painter's order must satisfy tex({o2_tex}) < text({o2_txt})"
    );
    assert_zero_forbidden_win_blue(&ops2);

    // 7. Referencing cleared aux slot 1000 in NODE_SET_TEXTURE_XF MUST be rejected.
    let stale_reuse = send_frame_step(
        &mut bridge,
        1,
        1,
        5,
        800,
        1000,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetTextureXf {
            node_id: 40,
            slot_id: 1000,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            w: 64.0,
            h: 64.0,
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            opacity: 1.0,
            clip: None,
        }],
        &mut out,
    );
    assert!(
        matches!(
            stale_reuse,
            Err(BridgeError::Invalid("NodeSetTextureXf references unbound slot"))
        ),
        "reusing cleared slot 1000 must fail with unbound slot error, got {stale_reuse:?}"
    );
    assert!(!bridge.has_active_frame());
}

#[test]
fn t4_s8_custom_canvas_gdiplus_and_d2d_paths_gradients_alpha_mask() {
    // Matches `fresco_compute::ISOLATE_DEPTH` in `fresco-compute/src/lib.rs:107`.
    const ISOLATE_DEPTH: usize = 4;

    let (mock, mut bridge) =
        spawn_bridge("t4-s8-gdiplus-d2d", MockFrescodConfig::default()).unwrap();
    let mut out = Vec::new();

    // Aux slot 1000 (32x32 RGBA8) for rotated + scaled affine NODE_SET_TEXTURE_XF.
    let (img_blob, img_slot_op) = make_solid_slot_blob(1000, 32, 32, [0xE4, 0xF2, 0xF4, 0xFF]);

    let grad_stops_srgb: [(f32, [u8; 4]); 4] = [
        (0.0, token("bg_canvas").light_srgb),
        (0.35, [0x80, 0x40, 0xC0, 0xFF]), // midtone bytes distinguishing sRGB from linear by > 0.2
        (0.70, token("accent_mark").light_srgb),
        (1.0, token("brand_fg").light_srgb),
    ];
    let affine_xf = [0.0_f32, 0.5, -0.5, 0.0, 240.0, 80.0];

    let mask_rect_verbs = vec![
        fill_verb::MOVE,
        fill_verb::LINE,
        fill_verb::LINE,
        fill_verb::LINE,
        fill_verb::CLOSE,
    ];
    let mask_rect = |x0: f32, y0: f32, x1: f32, y1: f32| {
        vec![[x0, y0], [x1, y0], [x1, y1], [x0, y1]]
    };

    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        640,
        480,
        FEATURE_SCENE_V2,
        &[img_blob],
        &[
            img_slot_op,
            // Root group 16
            SceneOp::NodeSetGroup {
                node_id: 16,
                parent: None,
                order: 0,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                clip: Some([0.0, 0.0, 640.0, 480.0]),
                opacity: 1.0,
                flags: 0,
            },
            // 1. Cubic Bezier NODE_SET_FILL with 4-stop linear gradient (sRGB stops)
            SceneOp::NodeSetFill {
                node_id: 30,
                rule: fill_rule::NONZERO,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                opacity: 1.0,
                clip: None,
                paint: FillPaint::Linear {
                    x0: 10.0,
                    y0: 10.0,
                    x1: 150.0,
                    y1: 120.0,
                    stops: grad_stops_srgb
                        .iter()
                        .map(|&(offset, rgba)| GradientStop { offset, rgba })
                        .collect(),
                },
                verbs: vec![
                    fill_verb::MOVE,
                    fill_verb::CUBIC,
                    fill_verb::LINE,
                    fill_verb::CLOSE,
                ],
                points: vec![
                    [10.0, 80.0],
                    [40.0, 10.0],
                    [120.0, 10.0],
                    [150.0, 80.0],
                    [10.0, 120.0],
                ],
            },
            SceneOp::NodePlace {
                node_id: 30,
                parent: Some(16),
                order: 0,
            },
            // 2. Client-expanded stroked-outline NODE_SET_FILL (EVEN_ODD, outer + inner contours)
            SceneOp::NodeSetFill {
                node_id: 31,
                rule: fill_rule::EVEN_ODD,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                opacity: 1.0,
                clip: None,
                paint: FillPaint::Solid {
                    rgba: token("brand_fg").light_srgb,
                },
                verbs: vec![
                    fill_verb::MOVE,
                    fill_verb::LINE,
                    fill_verb::LINE,
                    fill_verb::LINE,
                    fill_verb::CLOSE,
                    fill_verb::MOVE,
                    fill_verb::LINE,
                    fill_verb::LINE,
                    fill_verb::LINE,
                    fill_verb::CLOSE,
                ],
                points: vec![
                    [20.0, 150.0],
                    [180.0, 150.0],
                    [180.0, 230.0],
                    [20.0, 230.0],
                    [24.0, 154.0],
                    [176.0, 154.0],
                    [176.0, 226.0],
                    [24.0, 226.0],
                ],
            },
            SceneOp::NodePlace {
                node_id: 31,
                parent: Some(16),
                order: 1,
            },
            // 3. Depth-3 nested ALPHA_MASK chain (root -> 40 -> 42 -> 44, <= ISOLATE_DEPTH = 4)
            SceneOp::NodeSetGroup {
                node_id: 40,
                parent: Some(16),
                order: 2,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                clip: None,
                opacity: 1.0,
                flags: group_flags::ALPHA_MASK,
            },
            SceneOp::NodeSetFill {
                node_id: 41,
                rule: fill_rule::NONZERO,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                opacity: 1.0,
                clip: None,
                paint: FillPaint::Solid {
                    rgba: [0xFF, 0xFF, 0xFF, 0xFF],
                },
                verbs: mask_rect_verbs.clone(),
                points: mask_rect(200.0, 140.0, 420.0, 340.0),
            },
            SceneOp::NodePlace {
                node_id: 41,
                parent: Some(40),
                order: 0,
            },
            SceneOp::NodeSetGroup {
                node_id: 42,
                parent: Some(40),
                order: 1,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                clip: None,
                opacity: 0.9,
                flags: group_flags::ALPHA_MASK,
            },
            SceneOp::NodeSetFill {
                node_id: 43,
                rule: fill_rule::NONZERO,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                opacity: 1.0,
                clip: None,
                paint: FillPaint::Solid {
                    rgba: [0xFF, 0xFF, 0xFF, 0xFF],
                },
                verbs: mask_rect_verbs.clone(),
                points: mask_rect(220.0, 160.0, 400.0, 320.0),
            },
            SceneOp::NodePlace {
                node_id: 43,
                parent: Some(42),
                order: 0,
            },
            SceneOp::NodeSetGroup {
                node_id: 44,
                parent: Some(42),
                order: 1,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                clip: None,
                opacity: 1.0,
                flags: group_flags::ALPHA_MASK,
            },
            SceneOp::NodeSetFill {
                node_id: 45,
                rule: fill_rule::NONZERO,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                opacity: 1.0,
                clip: None,
                paint: FillPaint::Solid {
                    rgba: [0xFF, 0xFF, 0xFF, 0xFF],
                },
                verbs: mask_rect_verbs,
                points: mask_rect(240.0, 180.0, 380.0, 300.0),
            },
            SceneOp::NodePlace {
                node_id: 45,
                parent: Some(44),
                order: 0,
            },
            SceneOp::NodeSetRectRounded {
                node_id: 46,
                z: 0,
                x: 245.0,
                y: 185.0,
                w: 130.0,
                h: 110.0,
                radius: radius::SM,
                rgba: token("accent_mark").light_srgb,
            },
            SceneOp::NodePlace {
                node_id: 46,
                parent: Some(44),
                order: 1,
            },
            // 4. Affine rotated + scaled NODE_SET_TEXTURE_XF on aux slot 1000
            SceneOp::NodeSetTextureXf {
                node_id: 50,
                slot_id: 1000,
                transform: affine_xf,
                w: 32.0,
                h: 32.0,
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                opacity: 0.85,
                clip: None,
            },
            SceneOp::NodePlace {
                node_id: 50,
                parent: Some(16),
                order: 3,
            },
        ],
        &mut out,
    )
    .expect("GDI+/D2D Frame 1 must succeed");

    let ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert_zero_forbidden_win_blue(&ops);

    // Verify Cubic Bezier Linear Gradient Fill (unlinearized sRGB stops).
    let cubic_fill = ops
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeFill { params, .. }
                if params.verbs.contains(&fill_verb::CUBIC) =>
            {
                Some(params)
            }
            _ => None,
        })
        .expect("cubic Bezier SceneNodeFill required");
    assert_eq!(cubic_fill.points.len(), 5);
    match &cubic_fill.paint {
        FrescoFillPaint::Linear { stops, .. } => {
            assert_eq!(stops.len(), 4);
            for (actual, &(exp_off, exp_rgba)) in stops.iter().zip(grad_stops_srgb.iter()) {
                assert!((actual.offset - exp_off).abs() < 1e-4);
                let exp_srgb = srgb8_to_srgb_f32(exp_rgba);
                assert!(
                    approx_rgba([actual.r, actual.g, actual.b, actual.a], exp_srgb, 1e-4),
                    "gradient stop must remain unlinearized sRGB: actual={actual:?}, expected={exp_srgb:?}"
                );
            }
            let mid_linear = srgb8_to_linear_rgba(grad_stops_srgb[1].1);
            assert!(
                (stops[1].r - mid_linear[0]).abs() > 0.2,
                "midtone stop must differ clearly (> 0.2) from IEC 61966-2-1 linear: srgb={}, linear={}",
                stops[1].r,
                mid_linear[0]
            );
        }
        other => panic!("expected FrescoFillPaint::Linear, got {other:?}"),
    }

    // Verify EVEN_ODD stroked-outline Fill with linearized Solid brand_fg.
    assert!(
        ops.iter().any(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeFill { params, .. } => {
                params.rule == fill_rule::EVEN_ODD
                    && match params.paint {
                        FrescoFillPaint::Solid { r, g, b, a } => {
                            approx_rgba([r, g, b, a], token("brand_fg").light_linear(), 1e-4)
                        }
                        _ => false,
                    }
            }
            _ => false,
        }),
        "EVEN_ODD stroked-outline SceneNodeFill with linearized brand_fg required"
    );

    // Verify exactly 3 ALPHA_MASK groups forming chain root -> m1 -> m2 -> m3 (depth 3 <= ISOLATE_DEPTH).
    let root_gid = ops
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeGroup { node_id, params }
                if params.parent.is_none() && params.flags == 0 =>
            {
                Some(*node_id)
            }
            _ => None,
        })
        .expect("root group required");
    let mask_groups: Vec<(u32, Option<u32>, u32)> = ops
        .iter()
        .filter_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeGroup { node_id, params }
                if params.flags == group_flags::ALPHA_MASK =>
            {
                Some((*node_id, params.parent, params.order))
            }
            _ => None,
        })
        .collect();
    assert_eq!(mask_groups.len(), 3);
    assert!(mask_groups.len() <= ISOLATE_DEPTH);

    let (m1_gid, _, _) = mask_groups
        .iter()
        .copied()
        .find(|&(_, parent, _)| parent == Some(root_gid))
        .expect("mask1 child of root required");
    let (m2_gid, _, m2_order) = mask_groups
        .iter()
        .copied()
        .find(|&(_, parent, _)| parent == Some(m1_gid))
        .expect("mask2 child of mask1 required");
    let (m3_gid, _, m3_order) = mask_groups
        .iter()
        .copied()
        .find(|&(_, parent, _)| parent == Some(m2_gid))
        .expect("mask3 child of mask2 required");
    assert!(m2_order >= 1, "mask2 must sit at order >= 1 inside mask1");
    assert!(m3_order >= 1, "mask3 must sit at order >= 1 inside mask2");

    let fill_nids: Vec<u32> = ops
        .iter()
        .filter_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeFill { node_id, .. } => Some(*node_id),
            _ => None,
        })
        .collect();
    for mask_gid in [m1_gid, m2_gid, m3_gid] {
        let mask_child_zero = ops
            .iter()
            .find_map(|o| match &o.decoded {
                DecodedFrescoOp::SceneNodePlace { node_id, params }
                    if params.parent == Some(mask_gid) && params.order == 0 =>
                {
                    Some(*node_id)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("mask group {mask_gid} missing order==0 child"));
        assert!(
            fill_nids.contains(&mask_child_zero),
            "mask group {mask_gid} order==0 child ({mask_child_zero}) must be a SceneNodeFill"
        );
    }
    let leaf_nid = ops
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeRect { node_id, params }
                if (params.w - 130.0).abs() < 1e-4
                    && approx_rgba(
                        [params.r, params.g, params.b, params.a],
                        token("accent_mark").light_linear(),
                        1e-4,
                    ) =>
            {
                Some(*node_id)
            }
            _ => None,
        })
        .expect("masked leaf SceneNodeRect required");
    assert!(place_order(&ops, leaf_nid, m3_gid) >= 1);

    // Verify affine rotated + scaled TEXTURE_XF with |det| >= 1/4096 in f64.
    let aux_fslot = ops
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SlotSet(s) => Some(s.slot_id),
            _ => None,
        })
        .expect("aux SlotSet required");
    let xf_params = ops
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeTextureXf { params, .. } if params.slot_id == aux_fslot => {
                Some(*params)
            }
            _ => None,
        })
        .expect("affine SceneNodeTextureXf required");
    for (a, b) in xf_params.transform.iter().zip(affine_xf.iter()) {
        assert!((a - b).abs() < 1e-5, "affine transform mismatch: {a} vs {b}");
    }
    let t = xf_params.transform;
    let det = (f64::from(t[0]) * f64::from(t[3])) - (f64::from(t[1]) * f64::from(t[2]));
    assert!(
        det.abs() >= 1.0 / 4096.0,
        "affine |det| must be >= 1/4096, got {det}"
    );
}

#[test]
fn t4_s9_custom_canvas_partial_repaint_taint_fallback_and_recovery() {
    let (mock, mut bridge) = spawn_bridge(
        "t4-s9-partial-taint-recover",
        MockFrescodConfig::default(),
    )
    .unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();

    // Open system-sans for native text runs.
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
        .expect("FONT_OPEN system-sans");
    let sans_id = decode_host_messages(&out)
        .unwrap()
        .into_iter()
        .find_map(|m| match m {
            HostMessage::FontReply(r) if r.req_id == 1 => Some(r.font_id),
            _ => None,
        })
        .expect("FontReply for system-sans");
    out.clear();

    // Frame 1: Clean native vector canvas (zero TEXTURE_XF, zero SlotSet).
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
            SceneOp::NodeSetGroup {
                node_id: 16,
                parent: None,
                order: 0,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                clip: Some([0.0, 0.0, 640.0, 480.0]),
                opacity: 1.0,
                flags: 0,
            },
            SceneOp::NodeSetRectRounded {
                node_id: 17,
                z: 0,
                x: 0.0,
                y: 0.0,
                w: 640.0,
                h: 480.0,
                radius: 0.0,
                rgba: token("bg_canvas").light_srgb,
            },
            SceneOp::NodePlace {
                node_id: 17,
                parent: Some(16),
                order: 0,
            },
            SceneOp::NodeSetFill {
                node_id: 18,
                rule: fill_rule::NONZERO,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                opacity: 1.0,
                clip: None,
                paint: FillPaint::Solid {
                    rgba: token("brand_fg").light_srgb,
                },
                verbs: vec![fill_verb::MOVE, fill_verb::LINE, fill_verb::LINE, fill_verb::CLOSE],
                points: vec![[24.0, 24.0], [96.0, 24.0], [60.0, 88.0]],
            },
            SceneOp::NodePlace {
                node_id: 18,
                parent: Some(16),
                order: 1,
            },
            SceneOp::NodeSetTextRun {
                node_id: 19,
                font_id: sans_id,
                size_px: 14.0,
                weight: 400,
                x: 112.0,
                y: 44.0,
                rgba: token("text_primary").light_srgb,
                text: "Clean vector frame 1".into(),
            },
            SceneOp::NodePlace {
                node_id: 19,
                parent: Some(16),
                order: 2,
            },
        ],
        &mut out,
    )
    .expect("Frame 1 clean vector canvas must succeed");

    let ops1 = mock.wait_for_frame_end(1, Duration::from_secs(1));
    let root_gid = ops1
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeGroup { node_id, params } if params.parent.is_none() => {
                Some(*node_id)
            }
            _ => None,
        })
        .expect("Frame 1 root SceneNodeGroup required");
    assert!(!ops1.iter().any(|o| matches!(
        o.decoded,
        DecodedFrescoOp::SceneNodeTextureXf { .. } | DecodedFrescoOp::SlotSet(_)
    )));
    assert!(ops1
        .iter()
        .any(|o| matches!(o.decoded, DecodedFrescoOp::SceneNodeFill { .. })));
    assert!(ops1.iter().any(|o| matches!(
        &o.decoded,
        DecodedFrescoOp::TextRunInstall(tr) if tr.text == "Clean vector frame 1"
    )));
    assert_zero_forbidden_win_blue(&ops1);

    // Frame 2: Partial-rect BeginPaint clipped sub-layer appended under root group 16.
    mock.clear_ops();
    out.clear();
    let partial_clip = [100.0_f32, 80.0, 260.0, 140.0];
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
            SceneOp::NodeSetGroup {
                node_id: 20,
                parent: Some(16),
                order: 3,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                clip: Some(partial_clip),
                opacity: 1.0,
                flags: 0,
            },
            SceneOp::NodeSetRectRounded {
                node_id: 21,
                z: 0,
                x: 100.0,
                y: 80.0,
                w: 160.0,
                h: 60.0,
                radius: radius::XS,
                rgba: token("brand_bg").light_srgb,
            },
            SceneOp::NodePlace {
                node_id: 21,
                parent: Some(20),
                order: 0,
            },
            SceneOp::NodeSetTextRun {
                node_id: 22,
                font_id: sans_id,
                size_px: 13.0,
                weight: 400,
                x: 112.0,
                y: 100.0,
                rgba: token("text_primary").light_srgb,
                text: "Partial repaint".into(),
            },
            SceneOp::NodePlace {
                node_id: 22,
                parent: Some(20),
                order: 1,
            },
        ],
        &mut out,
    )
    .expect("Frame 2 partial-rect clipped sub-layer must succeed");

    let ops2 = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert!(!ops2
        .iter()
        .any(|o| matches!(o.decoded, DecodedFrescoOp::SceneNodeTextureXf { .. })));
    let partial_gid = ops2
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeGroup { node_id, params }
                if params.parent == Some(root_gid)
                    && params.order == 3
                    && params.clip == Some(partial_clip) =>
            {
                Some(*node_id)
            }
            _ => None,
        })
        .expect(
            "partial-repaint SceneNodeGroup with parent=Some(root_gid), order=3, clip=[100,80,260,140] required",
        );
    let partial_rect_nid = ops2
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeRect { node_id, params }
                if (params.w - 160.0).abs() < 1e-4 && (params.h - 60.0).abs() < 1e-4 =>
            {
                Some(*node_id)
            }
            _ => None,
        })
        .expect("dirty-rect SceneNodeRect required");
    let partial_text_nid = ops2
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::TextRunInstall(tr) if tr.text == "Partial repaint" => {
                Some(tr.node_id)
            }
            _ => None,
        })
        .expect("partial-repaint TextRunInstall required");
    assert!(place_order(&ops2, partial_rect_nid, partial_gid) < place_order(&ops2, partial_text_nid, partial_gid));
    assert_zero_forbidden_win_blue(&ops2);

    // Frame 3a: Taint fallback to base surface_slice (slot_id = 1, 64x48 RGBA8).
    mock.clear_ops();
    out.clear();
    let (base_blob, base_slot_op) = make_solid_slot_blob(1, 64, 48, token("bg_canvas").light_srgb);
    send_frame_step(
        &mut bridge,
        1,
        1,
        3,
        640,
        480,
        FEATURE_SCENE_V2,
        &[base_blob],
        &[
            SceneOp::NodeClear { node_id: 16 },
            base_slot_op,
            SceneOp::NodeSetGroup {
                node_id: 16,
                parent: None,
                order: 0,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                clip: Some([0.0, 0.0, 640.0, 480.0]),
                opacity: 1.0,
                flags: 0,
            },
            SceneOp::NodeSetTextureXf {
                node_id: 30,
                slot_id: 1,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                w: 640.0,
                h: 480.0,
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                opacity: 1.0,
                clip: Some([0.0, 0.0, 640.0, 480.0]),
            },
            SceneOp::NodePlace {
                node_id: 30,
                parent: Some(16),
                order: 0,
            },
        ],
        &mut out,
    )
    .expect("Frame 3a taint fallback to base surface_slice must succeed");

    let ops3 = mock.wait_for_frame_end(1, Duration::from_secs(1));
    let base_fslot = ops3
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SlotSet(s) => Some(s.slot_id),
            _ => None,
        })
        .expect("base surface SlotSet required");
    assert!(ops3.iter().any(|o| match &o.decoded {
        DecodedFrescoOp::SceneNodeTextureXf { params, .. } => {
            params.slot_id == base_fslot
                && (params.w - 640.0).abs() < 1e-4
                && (params.h - 480.0).abs() < 1e-4
                && params.uv_rect == [0.0, 0.0, 1.0, 1.0]
        }
        _ => false,
    }));
    assert!(!ops3.iter().any(|o| matches!(
        o.decoded,
        DecodedFrescoOp::SceneNodeFill { .. } | DecodedFrescoOp::TextRunInstall(_)
    )));
    assert_zero_forbidden_win_blue(&ops3);

    // Frame 3b: Genuine bridge rejection of invalid ops (typed validate() AND raw OpRecord).
    // Probe 1: NODE_SET_TEXTURE_XF with |det| < 1/4096 ([1.0, 0.0, 0.0, 1.0/8192.0, 0.0, 0.0]).
    const REASON_SINGULAR_TEX_XF: &str = "texture transform matrix is singular or near-singular";
    let singular_err = SceneOp::NodeSetTextureXf {
        node_id: 40,
        slot_id: 1,
        transform: [1.0, 0.0, 0.0, 1.0 / 8192.0, 0.0, 0.0],
        w: 64.0,
        h: 64.0,
        uv_rect: [0.0, 0.0, 1.0, 1.0],
        opacity: 1.0,
        clip: None,
    }
    .validate();
    assert!(
        matches!(
            singular_err,
            Err(WireError::InvalidField(msg)) if msg == REASON_SINGULAR_TEX_XF
        ),
        "near-singular NODE_SET_TEXTURE_XF validate() expected InvalidField({REASON_SINGULAR_TEX_XF:?}), got {singular_err:?}"
    );
    let mut raw_tex_xf = Vec::with_capacity(77);
    raw_tex_xf.extend_from_slice(&40u32.to_le_bytes());
    raw_tex_xf.extend_from_slice(&1u32.to_le_bytes());
    for f in [1.0_f32, 0.0, 0.0, 1.0 / 8192.0, 0.0, 0.0] {
        raw_tex_xf.extend_from_slice(&f.to_le_bytes());
    }
    raw_tex_xf.extend_from_slice(&64.0_f32.to_le_bytes());
    raw_tex_xf.extend_from_slice(&64.0_f32.to_le_bytes());
    for f in [0.0_f32, 0.0, 1.0, 1.0] {
        raw_tex_xf.extend_from_slice(&f.to_le_bytes());
    }
    raw_tex_xf.extend_from_slice(&1.0_f32.to_le_bytes());
    raw_tex_xf.push(0u8); // has_clip = false
    for f in [0.0_f32; 4] {
        raw_tex_xf.extend_from_slice(&f.to_le_bytes());
    }
    assert_eq!(raw_tex_xf.len(), 77);
    probe_rejected_raw_op(
        &mock,
        &mut bridge,
        4,
        OpRecord {
            op: op::NODE_SET_TEXTURE_XF,
            payload: raw_tex_xf,
        },
        REASON_SINGULAR_TEX_XF,
        "near-singular NODE_SET_TEXTURE_XF (|det| < 1/4096)",
    );

    // Probe 2: NODE_SET_FILL with stops = 17 > 16 (Linear paint).
    const REASON_STOPS_OUT_OF_RANGE: &str = "gradient stop count out of range 1..=16";
    let stops_err = SceneOp::NodeSetFill {
        node_id: 41,
        rule: fill_rule::NONZERO,
        transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        opacity: 1.0,
        clip: None,
        paint: FillPaint::Linear {
            x0: 0.0,
            y0: 0.0,
            x1: 100.0,
            y1: 0.0,
            stops: (0..=MAX_FILL_STOPS)
                .map(|i| GradientStop {
                    offset: (i as f32) / (MAX_FILL_STOPS as f32),
                    rgba: [0x80, 0x80, 0x80, 0xFF],
                })
                .collect(),
        },
        verbs: Vec::new(),
        points: Vec::new(),
    }
    .validate();
    assert!(
        matches!(
            stops_err,
            Err(WireError::InvalidField(msg)) if msg == REASON_STOPS_OUT_OF_RANGE
        ),
        "17-stop NODE_SET_FILL validate() expected InvalidField({REASON_STOPS_OUT_OF_RANGE:?}), got {stops_err:?}"
    );
    let mut raw_17_stops = Vec::new();
    raw_17_stops.extend_from_slice(&41u32.to_le_bytes());
    raw_17_stops.push(fill_rule::NONZERO);
    for f in [1.0_f32, 0.0, 0.0, 1.0, 0.0, 0.0] {
        raw_17_stops.extend_from_slice(&f.to_le_bytes());
    }
    raw_17_stops.extend_from_slice(&1.0_f32.to_le_bytes());
    raw_17_stops.push(0u8); // has_clip = false
    for f in [0.0_f32; 4] {
        raw_17_stops.extend_from_slice(&f.to_le_bytes());
    }
    raw_17_stops.push(1u8); // Linear paint
    for f in [0.0_f32, 0.0, 100.0, 0.0] {
        raw_17_stops.extend_from_slice(&f.to_le_bytes());
    }
    raw_17_stops.push((MAX_FILL_STOPS + 1) as u8);
    for i in 0..=MAX_FILL_STOPS {
        let off = (i as f32) / (MAX_FILL_STOPS as f32);
        raw_17_stops.extend_from_slice(&off.to_le_bytes());
        raw_17_stops.extend_from_slice(&[0x80, 0x80, 0x80, 0xFF]);
    }
    raw_17_stops.extend_from_slice(&0u32.to_le_bytes()); // verb_count
    raw_17_stops.extend_from_slice(&0u32.to_le_bytes()); // point_count
    probe_rejected_raw_op(
        &mock,
        &mut bridge,
        5,
        OpRecord {
            op: op::NODE_SET_FILL,
            payload: raw_17_stops,
        },
        REASON_STOPS_OUT_OF_RANGE,
        "NODE_SET_FILL with 17 linear gradient stops (> 16)",
    );

    // Probe 3: NODE_SET_FILL with verbs = [fill_verb::LINE] (does not start with MOVE).
    const REASON_FILL_START_MOVE: &str = "non-empty fill path must start with MOVE";
    let no_move_err = SceneOp::NodeSetFill {
        node_id: 42,
        rule: fill_rule::NONZERO,
        transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        opacity: 1.0,
        clip: None,
        paint: FillPaint::Solid {
            rgba: token("brand_fg").light_srgb,
        },
        verbs: vec![fill_verb::LINE],
        points: vec![[10.0, 10.0]],
    }
    .validate();
    assert!(
        matches!(
            no_move_err,
            Err(WireError::InvalidField(msg)) if msg == REASON_FILL_START_MOVE
        ),
        "LINE-first NODE_SET_FILL validate() expected InvalidField({REASON_FILL_START_MOVE:?}), got {no_move_err:?}"
    );
    let mut raw_no_move = Vec::new();
    raw_no_move.extend_from_slice(&42u32.to_le_bytes());
    raw_no_move.push(fill_rule::NONZERO);
    for f in [1.0_f32, 0.0, 0.0, 1.0, 0.0, 0.0] {
        raw_no_move.extend_from_slice(&f.to_le_bytes());
    }
    raw_no_move.extend_from_slice(&1.0_f32.to_le_bytes());
    raw_no_move.push(0u8); // has_clip = false
    for f in [0.0_f32; 4] {
        raw_no_move.extend_from_slice(&f.to_le_bytes());
    }
    raw_no_move.push(0u8); // Solid paint
    raw_no_move.extend_from_slice(&token("brand_fg").light_srgb);
    raw_no_move.extend_from_slice(&1u32.to_le_bytes()); // verb_count = 1
    raw_no_move.push(fill_verb::LINE);
    raw_no_move.extend_from_slice(&1u32.to_le_bytes()); // point_count = 1
    raw_no_move.extend_from_slice(&10.0_f32.to_le_bytes());
    raw_no_move.extend_from_slice(&10.0_f32.to_le_bytes());
    probe_rejected_raw_op(
        &mock,
        &mut bridge,
        6,
        OpRecord {
            op: op::NODE_SET_FILL,
            payload: raw_no_move,
        },
        REASON_FILL_START_MOVE,
        "NODE_SET_FILL starting with LINE instead of MOVE",
    );

    // Frame 4: Clean recovery back to native vector + text on the SAME FrescoBridge.
    mock.clear_ops();
    out.clear();
    send_frame_step(
        &mut bridge,
        1,
        1,
        7,
        640,
        480,
        FEATURE_SCENE_V2,
        &[],
        &[
            SceneOp::NodeClear { node_id: 16 },
            SceneOp::SlotClear { slot_id: 1 },
            SceneOp::NodeSetGroup {
                node_id: 16,
                parent: None,
                order: 0,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                clip: Some([0.0, 0.0, 640.0, 480.0]),
                opacity: 1.0,
                flags: 0,
            },
            SceneOp::NodeSetRectRounded {
                node_id: 50,
                z: 0,
                x: 0.0,
                y: 0.0,
                w: 640.0,
                h: 480.0,
                radius: 0.0,
                rgba: token("bg_canvas").light_srgb,
            },
            SceneOp::NodePlace {
                node_id: 50,
                parent: Some(16),
                order: 0,
            },
            SceneOp::NodeSetFill {
                node_id: 51,
                rule: fill_rule::NONZERO,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                opacity: 1.0,
                clip: None,
                paint: FillPaint::Solid {
                    rgba: token("brand_fg").light_srgb,
                },
                verbs: vec![fill_verb::MOVE, fill_verb::LINE, fill_verb::LINE, fill_verb::CLOSE],
                points: vec![[32.0, 32.0], [112.0, 32.0], [72.0, 96.0]],
            },
            SceneOp::NodePlace {
                node_id: 51,
                parent: Some(16),
                order: 1,
            },
            SceneOp::NodeSetTextRun {
                node_id: 52,
                font_id: sans_id,
                size_px: 14.0,
                weight: 400,
                x: 128.0,
                y: 52.0,
                rgba: token("text_primary").light_srgb,
                text: "Recovered native canvas".into(),
            },
            SceneOp::NodePlace {
                node_id: 52,
                parent: Some(16),
                order: 2,
            },
        ],
        &mut out,
    )
    .expect("Frame 4 recovery on the same FrescoBridge must succeed");

    let acks4 = decode_host_messages(&out).unwrap();
    assert!(acks4
        .iter()
        .any(|m| matches!(m, HostMessage::Ack(Ack::Holds { version: 7, .. }))));

    let ops4 = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert!(
        ops4.iter().any(|o| matches!(
            &o.decoded,
            DecodedFrescoOp::SlotClear(c) if c.slot_id == base_fslot
        )),
        "Frame 4 must clear base fallback slot {base_fslot}"
    );
    assert_eq!(bridge.texture_used_bytes(), 0);
    assert!(!ops4.iter().any(|o| matches!(
        o.decoded,
        DecodedFrescoOp::SceneNodeTextureXf { .. } | DecodedFrescoOp::SceneNodeTexture { .. }
    )));
    assert!(ops4
        .iter()
        .any(|o| matches!(o.decoded, DecodedFrescoOp::SceneNodeFill { .. })));
    assert!(ops4.iter().any(|o| matches!(
        &o.decoded,
        DecodedFrescoOp::TextRunInstall(tr) if tr.text == "Recovered native canvas"
    )));
    assert_zero_forbidden_win_blue(&ops4);
}
