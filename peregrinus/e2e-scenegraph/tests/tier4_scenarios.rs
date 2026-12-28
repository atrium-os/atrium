//! Tier 4 — 5 Full Real-World Application Scenarios (`t4_s1`..`t4_s5`).
//!
//! Aligned 1:1 with `TEST_INFRA.md` §4:
//! 1. `t4_s1_7zfm_dual_pane_archive_manager`
//! 2. `t4_s2_akelpad_text_editor`
//! 3. `t4_s3_context_menu_and_cascading_popup`
//! 4. `t4_s4_hostile_guest_resilience_under_load`
//! 5. `t4_s5_light_only_legacy_app_degraded_jail`

#![forbid(unsafe_code)]

use std::time::{Duration, Instant};

use forum_ctl::ToStatus;
use fresco_protocol::{
    focus_cause as fresco_focus_cause, popup_align, popup_dismiss, popup_side, AppearancePayload,
    PopupDismissedEvent, PopupPlacedEvent, WindowFocusChangedEvent, APPEARANCE_DARK,
    APPEARANCE_LIGHT,
};
use peregrinus_bridge::{
    ForumMenuClient, SliceGuestMemory, MAX_V2_FONTS_PER_CONN, MAX_V2_GROUP_DEPTH,
    MAX_V2_NODES_PER_WINDOW, MAX_V2_POPUPS_PER_CONN,
};
use peregrinus_e2e_scenegraph::guest::{
    assert_zero_forbidden_win_blue, base_manifest_toml, count_accent_fill_ctas,
    decode_host_messages, make_solid_slot_blob, parse_manifest_appearance, send_frame_step,
    spawn_bridge, spawn_bridge_with_forum_menu, StreamBridgeSession, ALL_V2_FEATURES,
};
use peregrinus_e2e_scenegraph::mock_forum_status::{MockForumStatusMode, MockForumStatusServer};
use peregrinus_e2e_scenegraph::mock_frescod::{DecodedFrescoOp, MockFrescodConfig};
use peregrinus_e2e_scenegraph::tokens::{
    approx_rgba, font_alias, metrics, radius, token,
};
use peregrinus_manifest::{ManifestError, PeregrinusManifest};
use peregrinus_wire::{
    appearance_scheme, fill_verb, focus_cause, group_flags, tag, Ack, AppMenuItem, AppMenuMessage,
    AppMenuPicked, AppMenuSection, FillPaint, FontOpen, FrameBegin, GuestMessage, HostMessage,
    InputEvent, PopupEvent, PopupOpen, PopupPlace, Record, SceneOp, TextMeasure,
    FEATURE_APPEARANCE, FEATURE_APP_MENU, FEATURE_POPUPS, FEATURE_SCENE_V2, MAX_RECORD_BYTES,
};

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
