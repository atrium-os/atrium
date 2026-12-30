//! Tier 1 — Feature Coverage (51 opaque-box tests: 5 per Feature Area FA1–FA9 + 6 FA11).
//!
//! Aligned 1:1 with `TEST_INFRA.md` §2.
//! Zero `assert!(true)`, zero `#[ignore]`, zero weakened M0 assertions.

#![forbid(unsafe_code)]

use std::time::{Duration, Instant};

use forum_ctl::ToStatus;
use fresco_protocol::{
    color_atlas_slot, control, focus_cause as fresco_focus_cause, popup_align, popup_dismiss,
    popup_side, AppearancePayload, FillPaint as FrescoFillPaint, InputKeyEvent,
    PopupDismissedEvent, PopupPlacedEvent, SlotKind, TextureFormat, WindowFocusChangedEvent,
    APPEARANCE_DARK, APPEARANCE_LIGHT, GLYPH_COLOR,
};
use peregrinus_bridge::{
    convert_to_rgba8, BridgeError, ForumMenuClient, SliceGuestMemory, MAX_V2_FONTS_PER_CONN,
    MAX_V2_GROUPS_PER_WINDOW, MAX_V2_GROUP_DEPTH, MAX_V2_NODES_PER_WINDOW, MAX_V2_POPUPS_PER_CONN,
};
use peregrinus_e2e_scenegraph::guest::{
    assert_zero_forbidden_win_blue, base_manifest_toml, count_accent_fill_ctas,
    decode_host_messages, make_color_emoji_glyph, make_glyph_run_op, make_mono_glyph,
    make_paired_color_atlas_blob, make_r8_atlas_blob, make_r8_atlas_blob_bytes,
    make_r8_slot_update_region, make_rgba8_slot_update_region, make_solid_slot_blob,
    make_texture_persp_op, parse_manifest_appearance, persp_rect_homography, persp_rotate_y,
    send_frame_step, spawn_bridge, spawn_bridge_with_forum_menu, StreamBridgeSession,
    ALL_V2_FEATURES, ALL_V2_PART3_FEATURES,
};
use peregrinus_e2e_scenegraph::mock_forum_status::{MockForumStatusMode, MockForumStatusServer};
use peregrinus_e2e_scenegraph::mock_frescod::{
    find_glyph_runs, find_slot_sets, find_slot_updates, find_texture_persps, DecodedFrescoOp,
    MockFrescodConfig,
};
use peregrinus_e2e_scenegraph::tokens::{
    approx_rgba, contrast_ratio_srgb, font_alias, is_forbidden_win_blue_srgb, metrics, radius,
    srgb8_to_linear_rgba, srgb8_to_srgb_f32, srgb_to_linear, token, verify_live_pergola_parity,
    SEMANTIC_TOKENS,
};
use peregrinus_wire::{
    app_menu_flags, appearance_scheme, fill_rule, fill_verb, focus_cause, group_flags, op, tag,
    Ack, AppMenuItem, AppMenuMessage, AppMenuPicked, AppMenuSection, Appearance, FillPaint,
    FontOpen, FontReply, FrameBegin, GradientStop, GuestMessage, GuestSgSeg, HostMessage,
    InputEvent, OpRecord, PixelFormat, PopupEvent, PopupOpen, PopupPlace, Record, SceneOp,
    ShmSurfaceDesc, TextMeasure, TextMeasureReply, WireError, COLOR_ATLAS_SLOT_XOR,
    FEATURE_APPEARANCE, FEATURE_APP_MENU, FEATURE_GLYPH_RUN, FEATURE_POPUPS, FEATURE_SCENE_V2,
    FEATURE_TEXTURE_PERSP, GLYPH_RUN_HEADER_LEN, MAX_RECORD_BYTES, NODE_SET_TEXTURE_PERSP_LEN,
};

// ============================================================================
// FA1 — FEN1 v2 Scene Ops & Frame Bracketing (5 tests)
// ============================================================================

#[test]
fn t1_fa1_01_wire_roundtrip_all_7_v2_scene_ops() {
    let begin = FrameBegin {
        window: 1,
        epoch: 42,
        base: 0,
        version: 1,
        width: 1024,
        height: 640,
        features: ALL_V2_FEATURES,
    };
    let begin_bytes = begin.encode();
    assert_eq!(begin_bytes.len(), 40, "v2 FrameBegin with features must be 40 B");
    assert_eq!(FrameBegin::decode(&begin_bytes).unwrap(), begin);

    let rect = SceneOp::NodeSetRectRounded {
        node_id: 10,
        z: 5,
        x: 12.5,
        y: 24.0,
        w: 120.0,
        h: 32.0,
        radius: radius::SM,
        rgba: token("accent_fill").light_srgb,
    };
    let rect_bytes = rect.encode().unwrap();
    assert_eq!(rect_bytes.len(), 34, "NODE_SET_RECT_ROUNDED must be 34 B");
    assert_eq!(SceneOp::decode(&rect_bytes).unwrap(), rect);

    let group = SceneOp::NodeSetGroup {
        node_id: 20,
        parent: Some(1),
        order: 3,
        transform: [1.0, 0.0, 0.0, 1.0, 16.0, 28.0],
        clip: Some([0.0, 0.0, 800.0, 600.0]),
        opacity: 0.95,
        flags: group_flags::SCROLL | group_flags::ISOLATE,
    };
    let group_bytes = group.encode().unwrap();
    assert_eq!(group_bytes.len(), 64, "NODE_SET_GROUP must be 64 B");
    assert_eq!(SceneOp::decode(&group_bytes).unwrap(), group);

    let place = SceneOp::NodePlace {
        node_id: 10,
        parent: Some(20),
        order: 7,
    };
    let place_bytes = place.encode().unwrap();
    assert_eq!(place_bytes.len(), 15, "NODE_PLACE must be 15 B");
    assert_eq!(SceneOp::decode(&place_bytes).unwrap(), place);

    for paint in [
        FillPaint::Solid {
            rgba: [0x9E, 0x66, 0x28, 0xFF],
        },
        FillPaint::Linear {
            x0: 0.0,
            y0: 0.0,
            x1: 100.0,
            y1: 0.0,
            stops: vec![
                GradientStop {
                    offset: 0.0,
                    rgba: [0xFA, 0xFB, 0xFC, 0xFF],
                },
                GradientStop {
                    offset: 1.0,
                    rgba: [0xE4, 0xE8, 0xEC, 0xFF],
                },
            ],
        },
        FillPaint::Radial {
            cx: 50.0,
            cy: 50.0,
            radius: 40.0,
            stops: vec![
                GradientStop {
                    offset: 0.0,
                    rgba: [0xBD, 0x7F, 0x3A, 0xFF],
                },
                GradientStop {
                    offset: 1.0,
                    rgba: [0x9E, 0x66, 0x28, 0x80],
                },
            ],
        },
    ] {
        let fill = SceneOp::NodeSetFill {
            node_id: 30,
            rule: fill_rule::EVEN_ODD,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            opacity: 1.0,
            clip: Some([0.0, 0.0, 200.0, 200.0]),
            paint,
            verbs: vec![
                fill_verb::MOVE,
                fill_verb::LINE,
                fill_verb::QUAD,
                fill_verb::CUBIC,
                fill_verb::CLOSE,
            ],
            points: vec![
                [0.0, 0.0],
                [50.0, 0.0],
                [75.0, 25.0],
                [50.0, 50.0],
                [40.0, 60.0],
                [10.0, 60.0],
                [0.0, 50.0],
            ],
        };
        let fill_bytes = fill.encode().unwrap();
        assert_eq!(SceneOp::decode(&fill_bytes).unwrap(), fill);
    }

    let fill_xf = SceneOp::NodeSetFillTransform {
        node_id: 30,
        transform: [2.0, 0.0, 0.0, 2.0, -10.0, 20.0],
        opacity: 0.75,
        clip: None,
    };
    let fill_xf_bytes = fill_xf.encode().unwrap();
    assert_eq!(fill_xf_bytes.len(), 51, "NODE_SET_FILL_TRANSFORM must be 51 B");
    assert_eq!(SceneOp::decode(&fill_xf_bytes).unwrap(), fill_xf);

    let tex_xf = SceneOp::NodeSetTextureXf {
        node_id: 40,
        slot_id: 1,
        transform: [1.0, 0.0, 0.0, 1.0, 8.0, 48.0],
        w: 64.0,
        h: 64.0,
        uv_rect: [0.0, 0.0, 0.5, 0.5],
        opacity: 1.0,
        clip: Some([0.0, 40.0, 640.0, 480.0]),
    };
    let tex_xf_bytes = tex_xf.encode().unwrap();
    assert_eq!(tex_xf_bytes.len(), 79, "NODE_SET_TEXTURE_XF must be 79 B");
    assert_eq!(SceneOp::decode(&tex_xf_bytes).unwrap(), tex_xf);

    let text_run = SceneOp::NodeSetTextRun {
        node_id: 50,
        font_id: 1,
        size_px: 15.0,
        weight: 500,
        x: 12.0,
        y: 8.0,
        rgba: token("text_primary").light_srgb,
        text: "Atrium".to_string(),
    };
    let text_bytes = text_run.encode().unwrap();
    assert_eq!(text_bytes.len(), 32 + "Atrium".len());
    assert_eq!(SceneOp::decode(&text_bytes).unwrap(), text_run);
}

#[test]
fn t1_fa1_02_bridge_rect_rounded_and_frame_bracketing() {
    let (mock, mut bridge) = spawn_bridge("t1-fa1-02", MockFrescodConfig::default()).unwrap();
    let mut out = Vec::new();
    let op_rect = SceneOp::NodeSetRectRounded {
        node_id: 100,
        z: 1,
        x: 16.0,
        y: 20.0,
        w: 120.0,
        h: metrics::BUTTON_HEIGHT_DEFAULT,
        radius: radius::SM,
        rgba: token("accent_fill").light_srgb,
    };

    send_frame_step(
        &mut bridge,
        1,
        1,
        7,
        640,
        480,
        FEATURE_SCENE_V2,
        &[],
        &[op_rect],
        &mut out,
    )
    .expect("bridge must accept FEN1 v2 NODE_SET_RECT_ROUNDED");

    let host_msgs = decode_host_messages(&out).unwrap();
    assert!(
        host_msgs.iter().any(|m| matches!(
            m,
            HostMessage::Ack(Ack::Holds {
                window: 1,
                epoch: 1,
                version: 7
            })
        )),
        "expected Ack::Holds for version 7, got {host_msgs:?}"
    );

    let ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    let begin_pos = ops
        .iter()
        .position(|o| matches!(o.decoded, DecodedFrescoOp::SceneFrameBegin))
        .expect("missing OP_SCENE_FRAME_BEGIN");
    let rect_pos = ops
        .iter()
        .position(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeRect { params, .. } => {
                (params.x - 16.0).abs() < 1e-4
                    && (params.w - 120.0).abs() < 1e-4
                    && (params.radius - radius::SM).abs() < 1e-4
            }
            _ => false,
        })
        .expect("missing rounded ATRIUM_CORE_RECT with radius=6.0");
    let end_pos = ops
        .iter()
        .rposition(|o| matches!(o.decoded, DecodedFrescoOp::SceneFrameEnd))
        .expect("missing OP_SCENE_FRAME_END");
    assert!(
        begin_pos < rect_pos && rect_pos < end_pos,
        "rect must be bracketed by scene_frame_begin/end"
    );
}

#[test]
fn t1_fa1_03_bridge_group_and_place_hierarchy_clip() {
    let (mock, mut bridge) = spawn_bridge("t1-fa1-03", MockFrescodConfig::default()).unwrap();
    let mut out = Vec::new();
    let frame_ops = vec![
        SceneOp::NodeSetGroup {
            node_id: 10,
            parent: None,
            order: 0,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            clip: Some([10.0, 20.0, 210.0, 120.0]),
            opacity: 1.0,
            flags: group_flags::SCROLL,
        },
        SceneOp::NodeSetGroup {
            node_id: 11,
            parent: Some(10),
            order: 1,
            transform: [1.0, 0.0, 0.0, 1.0, 4.0, 8.0],
            clip: None,
            opacity: 0.9,
            flags: group_flags::ISOLATE,
        },
        SceneOp::NodeSetRectRounded {
            node_id: 12,
            z: 0,
            x: 0.0,
            y: 0.0,
            w: 100.0,
            h: 32.0,
            radius: radius::MD,
            rgba: token("bg_elevated").light_srgb,
        },
        SceneOp::NodePlace {
            node_id: 12,
            parent: Some(11),
            order: 2,
        },
    ];

    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        640,
        480,
        FEATURE_SCENE_V2,
        &[],
        &frame_ops,
        &mut out,
    )
    .expect("bridge must translate GROUP + PLACE hierarchy");

    let ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    let parent_gid = ops
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeGroup { node_id, params }
                if params.parent.is_none()
                    && params.clip == Some([10.0, 20.0, 210.0, 120.0])
                    && params.flags == group_flags::SCROLL =>
            {
                Some(*node_id)
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("parent group missing or mismatched: {ops:?}"));
    let child_gid = ops
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeGroup { node_id, params }
                if params.parent == Some(parent_gid) && params.flags == group_flags::ISOLATE =>
            {
                Some(*node_id)
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("child group missing or mismatched: {ops:?}"));
    let rect_nid = ops
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeRect { node_id, params }
                if (params.w - 100.0).abs() < 1e-4 && (params.radius - radius::MD).abs() < 1e-4 =>
            {
                Some(*node_id)
            }
            _ => None,
        })
        .expect("child rect missing");
    assert!(
        ops.iter().any(|o| matches!(
            &o.decoded,
            DecodedFrescoOp::SceneNodePlace { node_id, params }
            if *node_id == rect_nid && params.parent == Some(child_gid) && params.order == 2
        )),
        "NODE_PLACE missing or mismatched: {ops:?}"
    );
}

#[test]
fn t1_fa1_04_bridge_fill_solid_linear_radial_and_fill_transform() {
    let (mock, mut bridge) = spawn_bridge("t1-fa1-04", MockFrescodConfig::default()).unwrap();
    let mut out = Vec::new();
    let verbs = vec![
        fill_verb::MOVE,
        fill_verb::LINE,
        fill_verb::QUAD,
        fill_verb::CUBIC,
        fill_verb::CLOSE,
    ];
    let points = vec![
        [0.0, 0.0],
        [40.0, 0.0],
        [50.0, 10.0],
        [40.0, 20.0],
        [30.0, 30.0],
        [10.0, 30.0],
        [0.0, 20.0],
    ];
    let frame_ops = vec![
        SceneOp::NodeSetFill {
            node_id: 201,
            rule: fill_rule::NONZERO,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            opacity: 1.0,
            clip: None,
            paint: FillPaint::Solid {
                rgba: token("accent_fill").light_srgb,
            },
            verbs: verbs.clone(),
            points: points.clone(),
        },
        SceneOp::NodeSetFill {
            node_id: 202,
            rule: fill_rule::EVEN_ODD,
            transform: [1.0, 0.0, 0.0, 1.0, 60.0, 0.0],
            opacity: 1.0,
            clip: None,
            paint: FillPaint::Linear {
                x0: 0.0,
                y0: 0.0,
                x1: 40.0,
                y1: 20.0,
                stops: vec![
                    GradientStop {
                        offset: 0.0,
                        rgba: [0x20, 0x40, 0x80, 0xFF],
                    },
                    GradientStop {
                        offset: 1.0,
                        rgba: [0xF2, 0xF4, 0xF6, 0xFF],
                    },
                ],
            },
            verbs: verbs.clone(),
            points: points.clone(),
        },
        SceneOp::NodeSetFill {
            node_id: 203,
            rule: fill_rule::NONZERO,
            transform: [1.0, 0.0, 0.0, 1.0, 120.0, 0.0],
            opacity: 0.8,
            clip: Some([0.0, 0.0, 300.0, 200.0]),
            paint: FillPaint::Radial {
                cx: 20.0,
                cy: 10.0,
                radius: 25.0,
                stops: vec![
                    GradientStop {
                        offset: 0.0,
                        rgba: [0xFF, 0xFF, 0xFF, 0xFF],
                    },
                    GradientStop {
                        offset: 0.5,
                        rgba: [0x80, 0x80, 0x80, 0xFF],
                    },
                    GradientStop {
                        offset: 1.0,
                        rgba: [0x18, 0x1C, 0x20, 0xFF],
                    },
                ],
            },
            verbs,
            points,
        },
        SceneOp::NodeSetFillTransform {
            node_id: 201,
            transform: [1.5, 0.0, 0.0, 1.5, 12.0, -4.0],
            opacity: 0.65,
            clip: Some([0.0, 0.0, 200.0, 100.0]),
        },
    ];

    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        640,
        480,
        FEATURE_SCENE_V2,
        &[],
        &frame_ops,
        &mut out,
    )
    .expect("bridge must translate FILL + FILL_TRANSFORM");

    let ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    let solid_nid = ops
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeFill { node_id, params }
                if params.rule == fill_rule::NONZERO
                    && matches!(params.paint, FrescoFillPaint::Solid { .. }) =>
            {
                Some(*node_id)
            }
            _ => None,
        })
        .expect("missing solid fill");
    assert!(ops.iter().any(|o| matches!(
        &o.decoded,
        DecodedFrescoOp::SceneNodeFill { params, .. }
        if params.rule == fill_rule::EVEN_ODD
            && matches!(&params.paint, FrescoFillPaint::Linear { stops, .. } if stops.len() == 2)
    )));
    assert!(ops.iter().any(|o| matches!(
        &o.decoded,
        DecodedFrescoOp::SceneNodeFill { params, .. }
        if matches!(&params.paint, FrescoFillPaint::Radial { stops, .. } if stops.len() == 3)
    )));
    assert!(ops.iter().any(|o| matches!(
        &o.decoded,
        DecodedFrescoOp::SceneNodeFillTransform { node_id, params }
        if *node_id == solid_nid && (params.opacity - 0.65).abs() < 1e-4 && params.transform[4] == 12.0
    )));
}

#[test]
fn t1_fa1_05_host_gated_v1_baseline_and_v2_appearance_activation() {
    // 1. Verify v1-only frame (`features = 0`, `NODE_SET_RECT`) remains intact.
    let (mock_v1, mut bridge_v1) = spawn_bridge("t1-fa1-05-v1", MockFrescodConfig::default()).unwrap();
    let mut out_v1 = Vec::new();
    send_frame_step(
        &mut bridge_v1,
        1,
        1,
        1,
        320,
        240,
        0,
        &[],
        &[SceneOp::NodeSetRect {
            node_id: 1,
            z: 0,
            x: 0,
            y: 0,
            width: 320,
            height: 240,
            rgba: [0xFA, 0xFB, 0xFC, 0xFF],
        }],
        &mut out_v1,
    )
    .expect("v1 frame must succeed");
    let v1_ops = mock_v1.wait_until(Duration::from_secs(1), |ops| {
        ops.iter().any(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeRect { params, .. } => {
                (params.w - 320.0).abs() < 1e-4 && (params.h - 240.0).abs() < 1e-4
            }
            _ => false,
        })
    });
    assert!(v1_ops.iter().any(|o| match &o.decoded {
        DecodedFrescoOp::SceneNodeRect { params, .. } => {
            (params.w - 320.0).abs() < 1e-4
                && (params.h - 240.0).abs() < 1e-4
                && params.radius == 0.0
        }
        _ => false,
    }));

    // 2. Verify host-gated activation over stream: bridge pushes TAG_APPEARANCE advertising
    // FEATURE_SCENE_V2 | FEATURE_APPEARANCE | FEATURE_POPUPS before guest emits v2 ops.
    let (mock_v2, bridge_v2) = spawn_bridge("t1-fa1-05-v2", MockFrescodConfig::default()).unwrap();
    let mut session = StreamBridgeSession::start(bridge_v2, 1, 1).unwrap();
    let initial = session.read_until(Duration::from_millis(400), |msgs| {
        msgs.iter().any(|m| matches!(m, HostMessage::Appearance(_)))
    });
    let app = initial
        .iter()
        .find_map(|m| match m {
            HostMessage::Appearance(a) => Some(*a),
            _ => None,
        })
        .expect("bridge must push initial TAG_APPEARANCE on connect to gate FEN1 v2");
    assert_ne!(
        app.host_features & FEATURE_SCENE_V2,
        0,
        "host_features must advertise FEATURE_SCENE_V2"
    );
    assert_ne!(
        app.host_features & FEATURE_APPEARANCE,
        0,
        "host_features must advertise FEATURE_APPEARANCE"
    );
    assert_ne!(
        app.host_features & FEATURE_POPUPS,
        0,
        "host_features must advertise FEATURE_POPUPS"
    );

    // Now guest emits v2 frame gated by received host_features.
    session
        .send(&GuestMessage::Begin(FrameBegin {
            window: 1,
            epoch: 1,
            base: 0,
            version: 1,
            width: 320,
            height: 240,
            features: FEATURE_SCENE_V2,
        }))
        .unwrap();
    let rect_rec = SceneOp::NodeSetRectRounded {
        node_id: 2,
        z: 0,
        x: 8.0,
        y: 8.0,
        w: 80.0,
        h: 32.0,
        radius: radius::SM,
        rgba: token("accent_fill").light_srgb,
    }
    .to_op_record()
    .unwrap();
    session.send(&GuestMessage::Op(rect_rec)).unwrap();
    session.send(&GuestMessage::End { version: 1 }).unwrap();

    let acks = session.read_until(Duration::from_millis(500), |msgs| {
        msgs.iter().any(|m| matches!(m, HostMessage::Ack(_)))
    });
    assert!(
        acks.iter().any(|m| matches!(m, HostMessage::Ack(Ack::Holds { version: 1, .. }))),
        "expected Ack::Holds after v2 frame, got {acks:?}"
    );
    let v2_ops = mock_v2.wait_for_frame_end(1, Duration::from_secs(1));
    let _ = session.finish();
    assert!(
        v2_ops.iter().any(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeRect { params, .. } => {
                (params.x - 8.0).abs() < 1e-4
                    && (params.y - 8.0).abs() < 1e-4
                    && (params.w - 80.0).abs() < 1e-4
                    && (params.h - 32.0).abs() < 1e-4
                    && (params.radius - radius::SM).abs() < 1e-4
                    && approx_rgba(
                        [params.r, params.g, params.b, params.a],
                        token("accent_fill").light_linear(),
                        1e-4,
                    )
            }
            _ => false,
        }),
        "expected rounded accent_fill rect (8,8,80x32,r=6), got {v2_ops:?}"
    );
}

// ============================================================================
// FA2 — Color Space & Atrium Light/Dark Token Parity (5 tests)
// ============================================================================

#[test]
fn t1_fa2_01_iec_61966_2_1_transfer_reference_vectors() {
    assert_eq!(srgb_to_linear(0x00), 0.0);
    assert!((srgb_to_linear(0x0A) - 0.003_035_27).abs() < 1e-5);
    assert!((srgb_to_linear(0x0B) - 0.003_346_54).abs() < 1e-5);
    assert!((srgb_to_linear(0x80) - 0.215_860_5).abs() < 1e-5);
    assert!((srgb_to_linear(0xFF) - 1.0).abs() < 1e-6);

    let accent_lin = srgb8_to_linear_rgba([0x9E, 0x66, 0x28, 0xFF]);
    assert!(approx_rgba(
        accent_lin,
        [0.341_914_4, 0.132_868_3, 0.021_219_0, 1.0],
        1e-4
    ));
    // Confirm live pergola/src/color.rs uses identical transfer constants.
    verify_live_pergola_parity().expect("live pergola color/token parity must hold");
}

#[test]
fn t1_fa2_02_bridge_linearizes_solid_colors_across_rect_fill_text() {
    let (mock, mut bridge) = spawn_bridge("t1-fa2-02", MockFrescodConfig::default()).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();

    // Open a font first so NODE_SET_TEXT_RUN references a valid font_id.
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
        .expect("FONT_OPEN must succeed");
    let replies = decode_host_messages(&out).unwrap();
    let font_id = replies
        .iter()
        .find_map(|m| match m {
            HostMessage::FontReply(r) if r.req_id == 1 => Some(r.font_id),
            _ => None,
        })
        .expect("missing FontReply");
    assert!(font_id > 0);
    out.clear();

    let wire_rgba = [0x80u8, 0x9E, 0x66, 0x80];
    let expected = srgb8_to_linear_rgba(wire_rgba);

    let frame_ops = vec![
        SceneOp::NodeSetRectRounded {
            node_id: 1,
            z: 0,
            x: 0.0,
            y: 0.0,
            w: 100.0,
            h: 32.0,
            radius: radius::SM,
            rgba: wire_rgba,
        },
        SceneOp::NodeSetFill {
            node_id: 2,
            rule: fill_rule::NONZERO,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            opacity: 1.0,
            clip: None,
            paint: FillPaint::Solid { rgba: wire_rgba },
            verbs: vec![fill_verb::MOVE, fill_verb::LINE, fill_verb::LINE, fill_verb::CLOSE],
            points: vec![[0.0, 0.0], [20.0, 0.0], [20.0, 20.0]],
        },
        SceneOp::NodeSetTextRun {
            node_id: 3,
            font_id,
            size_px: 15.0,
            weight: 400,
            x: 10.0,
            y: 10.0,
            rgba: wire_rgba,
            text: "Linear".to_string(),
        },
    ];
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        400,
        300,
        FEATURE_SCENE_V2,
        &[],
        &frame_ops,
        &mut out,
    )
    .expect("v2 solid color frame must succeed");

    let ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    let rect = ops
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeRect { node_id: 1, params } => Some(params),
            _ => None,
        })
        .expect("missing rect node 1");
    assert!(
        approx_rgba([rect.r, rect.g, rect.b, rect.a], expected, 1e-4),
        "rect RGBA {:?} != expected linear {:?}",
        [rect.r, rect.g, rect.b, rect.a],
        expected
    );

    let fill_rgba = ops
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeFill { node_id: 2, params } => match params.paint {
                FrescoFillPaint::Solid { r, g, b, a } => Some([r, g, b, a]),
                _ => None,
            },
            _ => None,
        })
        .expect("missing solid fill node 2");
    assert!(
        approx_rgba(fill_rgba, expected, 1e-4),
        "solid fill RGBA {fill_rgba:?} != expected linear {expected:?}"
    );

    let text_rgba = ops
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::TextRunInstall(tr) if tr.node_id == 3 => Some([tr.r, tr.g, tr.b, tr.a]),
            _ => None,
        })
        .expect("missing text run node 3");
    assert!(
        approx_rgba(text_rgba, expected, 1e-4),
        "text run RGBA {text_rgba:?} != expected linear {expected:?}"
    );
}

#[test]
fn t1_fa2_03_bridge_preserves_srgb_on_gradient_stops() {
    let (mock, mut bridge) = spawn_bridge("t1-fa2-03", MockFrescodConfig::default()).unwrap();
    let mut out = Vec::new();
    let stop_wire = [0x80u8, 0x40, 0xC0, 0xFF];
    let expected_srgb = srgb8_to_srgb_f32(stop_wire);

    let ops_in = vec![
        SceneOp::NodeSetFill {
            node_id: 10,
            rule: fill_rule::NONZERO,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            opacity: 1.0,
            clip: None,
            paint: FillPaint::Linear {
                x0: 0.0,
                y0: 0.0,
                x1: 100.0,
                y1: 0.0,
                stops: vec![GradientStop {
                    offset: 0.5,
                    rgba: stop_wire,
                }],
            },
            verbs: vec![fill_verb::MOVE, fill_verb::LINE, fill_verb::LINE, fill_verb::CLOSE],
            points: vec![[0.0, 0.0], [100.0, 0.0], [100.0, 40.0]],
        },
        SceneOp::NodeSetFill {
            node_id: 11,
            rule: fill_rule::NONZERO,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, 50.0],
            opacity: 1.0,
            clip: None,
            paint: FillPaint::Radial {
                cx: 20.0,
                cy: 20.0,
                radius: 20.0,
                stops: vec![GradientStop {
                    offset: 0.25,
                    rgba: stop_wire,
                }],
            },
            verbs: vec![fill_verb::MOVE, fill_verb::LINE, fill_verb::LINE, fill_verb::CLOSE],
            points: vec![[0.0, 0.0], [40.0, 0.0], [40.0, 40.0]],
        },
    ];
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        300,
        200,
        FEATURE_SCENE_V2,
        &[],
        &ops_in,
        &mut out,
    )
    .expect("gradient fill frame must succeed");

    let recorded = mock.wait_for_frame_end(1, Duration::from_secs(1));
    let lin_stop = recorded
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeFill { params, .. } => match &params.paint {
                FrescoFillPaint::Linear { stops, .. } => stops.first().copied(),
                _ => None,
            },
            _ => None,
        })
        .expect("missing linear gradient fill");
    let rad_stop = recorded
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeFill { params, .. } => match &params.paint {
                FrescoFillPaint::Radial { stops, .. } => stops.first().copied(),
                _ => None,
            },
            _ => None,
        })
        .expect("missing radial gradient fill");
    for (label, stop) in [("linear", lin_stop), ("radial", rad_stop)] {
        let got = [stop.r, stop.g, stop.b, stop.a];
        assert!(
            approx_rgba(got, expected_srgb, 1e-4),
            "{label} GradientStop MUST stay sRGB {expected_srgb:?}, got {got:?}"
        );
        assert!(
            (stop.r - srgb_to_linear(0x80)).abs() > 0.2,
            "{label} GradientStop was erroneously linearized!"
        );
    }
}

#[test]
fn t1_fa2_04_live_pergola_37_token_parity_wcag_and_zero_win_blue() {
    assert_eq!(SEMANTIC_TOKENS.len(), 37, "expected all 37 Semantic tokens");
    verify_live_pergola_parity().expect("live parity with pergola/src/theme/tokens.rs must hold");

    // Zero forbidden Windows #0078D7 tech-blue anywhere in Light or Dark tokens.
    for t in SEMANTIC_TOKENS {
        assert!(
            !is_forbidden_win_blue_srgb(t.light_srgb),
            "light token {} matches forbidden #0078D7",
            t.name
        );
        assert!(
            !is_forbidden_win_blue_srgb(t.dark_srgb),
            "dark token {} matches forbidden #0078D7",
            t.name
        );
    }

    // §4 WCAG 2.2 contrast floors.
    let c_on_accent = contrast_ratio_srgb(
        token("text_on_accent").light_srgb,
        token("accent_fill").light_srgb,
    );
    assert!(c_on_accent >= 4.5, "text-on-accent on accent-fill = {c_on_accent:.2}");

    let c_accent_fg_light = contrast_ratio_srgb(
        token("accent_fg").light_srgb,
        token("bg_canvas").light_srgb,
    );
    assert!(c_accent_fg_light >= 4.5, "light accent-fg on bg-canvas = {c_accent_fg_light:.2}");

    let c_accent_fg_dark = contrast_ratio_srgb(
        token("accent_fg").dark_srgb,
        token("bg_canvas").dark_srgb,
    );
    assert!(c_accent_fg_dark >= 4.5, "dark accent-fg on bg-canvas = {c_accent_fg_dark:.2}");

    let c_border_ctl_light = contrast_ratio_srgb(
        token("border_control").light_srgb,
        token("bg_canvas").light_srgb,
    );
    assert!(c_border_ctl_light >= 3.0, "light border-control on bg-canvas = {c_border_ctl_light:.2}");

    let c_danger_btn = contrast_ratio_srgb(
        token("text_on_accent").light_srgb,
        token("danger_fill").light_srgb,
    );
    assert!(c_danger_btn >= 4.5, "text-on-accent on danger-fill = {c_danger_btn:.2}");

    let c_brand_light = contrast_ratio_srgb(
        token("brand_fg").light_srgb,
        token("brand_bg").light_srgb,
    );
    let c_brand_dark = contrast_ratio_srgb(
        token("brand_fg").dark_srgb,
        token("brand_bg").dark_srgb,
    );
    assert!(c_brand_light >= 5.0 && c_brand_dark >= 5.0);
}

#[test]
fn t1_fa2_05_section14_control_metrics_and_single_cta_restraint() {
    let (mock, mut bridge) = spawn_bridge("t1-fa2-05", MockFrescodConfig::default()).unwrap();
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
        .expect("FONT_OPEN must succeed");
    let font_id = decode_host_messages(&out)
        .unwrap()
        .into_iter()
        .find_map(|m| match m {
            HostMessage::FontReply(r) => Some(r.font_id),
            _ => None,
        })
        .unwrap();
    out.clear();

    // Standard §14 Atrium Light dialog: 1 Primary CTA, 1 Secondary, 1 EDIT, 1 Checkbox, 1 Disabled button.
    let ops = vec![
        // Dialog surface (radius-lg = 12)
        SceneOp::NodeSetRectRounded {
            node_id: 1,
            z: 0,
            x: 0.0,
            y: 0.0,
            w: 420.0,
            h: 240.0,
            radius: radius::LG,
            rgba: token("bg_elevated").light_srgb,
        },
        // Primary CTA (accent-fill #9E6628, radius-sm 6)
        SceneOp::NodeSetRectRounded {
            node_id: 2,
            z: 1,
            x: 300.0,
            y: 184.0,
            w: 96.0,
            h: metrics::BUTTON_HEIGHT_DEFAULT,
            radius: radius::SM,
            rgba: token("accent_fill").light_srgb,
        },
        SceneOp::NodeSetTextRun {
            node_id: 3,
            font_id,
            size_px: 15.0,
            weight: 500,
            x: 336.0,
            y: 192.0,
            rgba: token("text_on_accent").light_srgb,
            text: "OK".to_string(),
        },
        // Secondary button (bg-elevated + 1px border-strong, radius-sm 6)
        SceneOp::NodeSetRectRounded {
            node_id: 4,
            z: 1,
            x: 192.0,
            y: 184.0,
            w: 96.0,
            h: metrics::BUTTON_HEIGHT_DEFAULT,
            radius: radius::SM,
            rgba: token("border_strong").light_srgb,
        },
        SceneOp::NodeSetRectRounded {
            node_id: 5,
            z: 2,
            x: 193.0,
            y: 185.0,
            w: 94.0,
            h: 30.0,
            radius: radius::SM - 1.0,
            rgba: token("bg_elevated").light_srgb,
        },
        // Text field (bg-canvas, radius-xs 4)
        SceneOp::NodeSetRectRounded {
            node_id: 6,
            z: 1,
            x: 24.0,
            y: 56.0,
            w: 372.0,
            h: metrics::INPUT_HEIGHT_DEFAULT,
            radius: radius::XS,
            rgba: token("bg_canvas").light_srgb,
        },
        // Disabled button group with opacity == 1.0 (no alpha fade!)
        SceneOp::NodeSetGroup {
            node_id: 7,
            parent: None,
            order: 3,
            transform: [1.0, 0.0, 0.0, 1.0, 24.0, 184.0],
            clip: None,
            opacity: 1.0,
            flags: 0,
        },
        SceneOp::NodeSetRectRounded {
            node_id: 8,
            z: 1,
            x: 0.0,
            y: 0.0,
            w: 96.0,
            h: metrics::BUTTON_HEIGHT_DEFAULT,
            radius: radius::SM,
            rgba: token("border_default").light_srgb,
        },
        SceneOp::NodeSetTextRun {
            node_id: 9,
            font_id,
            size_px: 15.0,
            weight: 400,
            x: 16.0,
            y: 8.0,
            rgba: token("text_disabled").light_srgb,
            text: "Apply".to_string(),
        },
    ];
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        420,
        240,
        FEATURE_SCENE_V2,
        &[],
        &ops,
        &mut out,
    )
    .expect("dialog frame must succeed");

    let recorded = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert_zero_forbidden_win_blue(&recorded);
    assert!(
        count_accent_fill_ctas(&recorded) <= metrics::MAX_PRIMARY_CTAS_PER_WINDOW,
        "at most 1 accent-fill primary CTA per window"
    );
    assert_eq!(count_accent_fill_ctas(&recorded), 1);
    assert!(recorded.iter().any(|o| matches!(
        &o.decoded,
        DecodedFrescoOp::SceneNodeGroup { params, .. }
        if (params.transform[4] - 24.0).abs() < 1e-4 && (params.opacity - 1.0).abs() < 1e-6
    )));
}

// ============================================================================
// FA3 — Text & Font RPC (5 tests)
// ============================================================================

#[test]
fn t1_fa3_01_wire_roundtrip_font_and_text_measure_records() {
    let fo = FontOpen {
        req_id: 7,
        name: "system-sans".to_string(),
    };
    let fo_bytes = fo.encode().unwrap();
    assert_eq!(fo_bytes.len(), 6 + "system-sans".len());
    assert_eq!(FontOpen::decode(&fo_bytes).unwrap(), fo);

    let fc_rec = GuestMessage::FontClose { font_id: 3 }.to_record().unwrap();
    assert_eq!(fc_rec.tag, tag::FONT_CLOSE);
    assert_eq!(fc_rec.body.len(), 4);
    assert_eq!(
        GuestMessage::decode_record(fc_rec).unwrap(),
        GuestMessage::FontClose { font_id: 3 }
    );

    let tm = TextMeasure {
        req_id: 11,
        font_id: 3,
        size_px: 15.0,
        weight: 500,
        text: "Hello Café".to_string(),
    };
    let tm_bytes = tm.encode().unwrap();
    assert_eq!(tm_bytes.len(), 18 + "Hello Café".len());
    assert_eq!(TextMeasure::decode(&tm_bytes).unwrap(), tm);

    let fr = FontReply {
        req_id: 7,
        font_id: 3,
        units_per_em: 1000,
        ascent_units: 780,
        descent_units: -220,
        mono_advance_units: 0,
    };
    let fr_bytes = fr.encode();
    assert_eq!(fr_bytes.len(), 24);
    assert_eq!(FontReply::decode(&fr_bytes).unwrap(), fr);

    let tmr = TextMeasureReply {
        req_id: 11,
        width_px: 82.5,
        ascent_px: 11.7,
        descent_px: -3.3,
    };
    let tmr_bytes = tmr.encode().unwrap();
    assert_eq!(tmr_bytes.len(), 16);
    assert_eq!(TextMeasureReply::decode(&tmr_bytes).unwrap(), tmr);
}

#[test]
fn t1_fa3_02_bridge_font_open_metrics_and_font_close() {
    let (mock, mut bridge) = spawn_bridge("t1-fa3-02", MockFrescodConfig::default()).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();

    bridge
        .handle_guest_message(
            GuestMessage::FontOpen(FontOpen {
                req_id: 7,
                name: font_alias::SANS.to_string(),
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("FONT_OPEN must succeed");

    let replies = decode_host_messages(&out).unwrap();
    let fr = replies
        .iter()
        .find_map(|m| match m {
            HostMessage::FontReply(r) => Some(*r),
            _ => None,
        })
        .expect("expected TAG_FONT_REPLY");
    assert_eq!(fr.req_id, 7);
    assert!(fr.font_id > 0);
    assert_eq!(fr.units_per_em, 1000);
    assert_eq!(fr.ascent_units, 780);
    assert_eq!(fr.descent_units, -220);

    bridge
        .handle_guest_message(
            GuestMessage::FontClose {
                font_id: fr.font_id,
            },
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("FONT_CLOSE must succeed");

    let ops = mock.wait_until(Duration::from_secs(1), |ops| {
        ops.iter().any(|o| matches!(o.decoded, DecodedFrescoOp::FontClose(_)))
    });
    assert!(ops.iter().any(|o| matches!(
        &o.decoded,
        DecodedFrescoOp::FontClose(p) if p.font_id == fr.font_id
    )));
}

#[test]
fn t1_fa3_03_bridge_font_open_not_found_returns_zero_non_fatally() {
    let (_mock, mut bridge) = spawn_bridge("t1-fa3-03", MockFrescodConfig::default()).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();

    bridge
        .handle_guest_message(
            GuestMessage::FontOpen(FontOpen {
                req_id: 8,
                name: "nonexistent-atrium-font-xyz".to_string(),
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("not-found FONT_OPEN must be non-fatal");

    bridge
        .handle_guest_message(
            GuestMessage::FontOpen(FontOpen {
                req_id: 9,
                name: font_alias::MONO.to_string(),
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("subsequent valid FONT_OPEN must still succeed");

    let replies = decode_host_messages(&out).unwrap();
    assert!(replies.iter().any(|m| matches!(
        m,
        HostMessage::FontReply(r) if r.req_id == 8 && r.font_id == 0
    )));
    assert!(replies.iter().any(|m| matches!(
        m,
        HostMessage::FontReply(r) if r.req_id == 9 && r.font_id > 0 && r.mono_advance_units == 600
    )));
}

#[test]
fn t1_fa3_04_bridge_text_measure_monotonic_width() {
    let (_mock, mut bridge) = spawn_bridge("t1-fa3-04", MockFrescodConfig::default()).unwrap();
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
        .expect("FONT_OPEN must succeed");
    let font_id = decode_host_messages(&out)
        .unwrap()
        .into_iter()
        .find_map(|m| match m {
            HostMessage::FontReply(r) => Some(r.font_id),
            _ => None,
        })
        .unwrap();
    out.clear();

    for (req_id, text) in [(101u32, "A"), (102u32, "AAAAA")] {
        bridge
            .handle_guest_message(
                GuestMessage::TextMeasure(TextMeasure {
                    req_id,
                    font_id,
                    size_px: 15.0,
                    weight: 500,
                    text: text.to_string(),
                }),
                &mem,
                Some(&mut out),
                Instant::now(),
            )
            .expect("TEXT_MEASURE must succeed");
    }

    let replies = decode_host_messages(&out).unwrap();
    let w1 = replies
        .iter()
        .find_map(|m| match m {
            HostMessage::TextMeasureReply(r) if r.req_id == 101 => Some(r.width_px),
            _ => None,
        })
        .expect("missing TextMeasureReply 101");
    let w5 = replies
        .iter()
        .find_map(|m| match m {
            HostMessage::TextMeasureReply(r) if r.req_id == 102 => Some(r.width_px),
            _ => None,
        })
        .expect("missing TextMeasureReply 102");
    assert!(w1.is_finite() && w1 > 0.0);
    assert!(w5 > w1, "expected width(\"AAAAA\")={w5} > width(\"A\")={w1}");
}

#[test]
fn t1_fa3_05_bridge_text_run_em_box_top_weight_zero_utf8() {
    let (mock, mut bridge) = spawn_bridge("t1-fa3-05", MockFrescodConfig::default()).unwrap();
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
        .expect("FONT_OPEN must succeed");
    let font_id = decode_host_messages(&out)
        .unwrap()
        .into_iter()
        .find_map(|m| match m {
            HostMessage::FontReply(r) => Some(r.font_id),
            _ => None,
        })
        .unwrap();
    out.clear();

    let text = "Atrium — Café";
    let rgba = token("text_primary").light_srgb;
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        400,
        200,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetTextRun {
            node_id: 77,
            font_id,
            size_px: 15.0,
            weight: 0,
            x: 12.0,
            y: 24.0,
            rgba,
            text: text.to_string(),
        }],
        &mut out,
    )
    .expect("NODE_SET_TEXT_RUN must succeed");

    let ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    let tr = ops
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::TextRunInstall(p) if p.text == text => Some(p),
            _ => None,
        })
        .expect("missing OP_TEXT_RUN_INSTALL for UTF-8 text run");
    assert!((tr.y - 24.0).abs() < 1e-4, "y must be em-box top 24.0");
    assert_eq!(tr.weight, 400, "wire weight=0 must normalize to 400 Regular");
    assert_eq!(tr.text, text);
    assert!(approx_rgba(
        [tr.r, tr.g, tr.b, tr.a],
        srgb8_to_linear_rgba(rgba),
        1e-4
    ));
}

// ============================================================================
// FA4 — Anchored Popups (5 tests)
// ============================================================================

#[test]
fn t1_fa4_01_wire_roundtrip_popup_open_place_close_event() {
    let po = PopupOpen {
        popup_id: 10,
        parent_window: 1,
        anchor: [40.0, 28.0, 80.0, 24.0],
        side: popup_side::ABOVE,
        align: popup_align::CENTER,
        width: 200,
        height: 160,
        grab: true,
    };
    let po_bytes = po.encode().unwrap();
    assert_eq!(po_bytes.len(), 35);
    assert_eq!(PopupOpen::decode(&po_bytes).unwrap(), po);

    let pp = PopupPlace {
        popup_id: 10,
        anchor: [120.0, 140.0, 0.0, 0.0],
        side: popup_side::RIGHT,
        align: popup_align::START,
        width: 180,
        height: 120,
    };
    let pp_bytes = pp.encode().unwrap();
    assert_eq!(pp_bytes.len(), 30);
    assert_eq!(PopupPlace::decode(&pp_bytes).unwrap(), pp);

    let pc_rec = GuestMessage::PopupClose { popup_id: 10 }.to_record().unwrap();
    assert_eq!(pc_rec.tag, tag::POPUP_CLOSE);
    assert_eq!(pc_rec.body.len(), 4);
    assert_eq!(
        GuestMessage::decode_record(pc_rec).unwrap(),
        GuestMessage::PopupClose { popup_id: 10 }
    );

    let placed = PopupEvent::Placed {
        popup_id: 10,
        x: 40.0,
        y: 52.0,
        width: 200.0,
        height: 160.0,
        side: popup_side::BELOW,
    };
    let placed_bytes = placed.encode().unwrap();
    assert_eq!(placed_bytes.len(), 22);
    assert_eq!(PopupEvent::decode(&placed_bytes).unwrap(), placed);

    let dismissed = PopupEvent::Dismissed {
        popup_id: 10,
        reason: popup_dismiss::PRESS_OUTSIDE,
    };
    let dis_bytes = dismissed.encode().unwrap();
    assert_eq!(dis_bytes.len(), 22);
    assert_eq!(PopupEvent::decode(&dis_bytes).unwrap(), dismissed);
}

#[test]
fn t1_fa4_02_bridge_popup_open_logical_points_and_placed_event() {
    let cfg = MockFrescodConfig {
        scale_milli: 2000, // 2x HiDPI: popup coords MUST be parent logical points
        ..MockFrescodConfig::default()
    };
    let (mock, mut bridge) = spawn_bridge("t1-fa4-02", cfg).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();
    let parent_fwin = bridge.ensure_window(1, 800, 600).unwrap();

    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 50,
                parent_window: 1,
                anchor: [40.0, 28.0, 80.0, 24.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 200,
                height: 160,
                grab: true,
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("TAG_POPUP_OPEN must succeed");

    let ops = mock.wait_until(Duration::from_secs(1), |ops| {
        ops.iter().any(|o| matches!(o.decoded, DecodedFrescoOp::PopupCreate { .. }))
    });
    let (req, popup_fwin) = ops
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::PopupCreate { req, assigned_id } => Some((*req, *assigned_id)),
            _ => None,
        })
        .expect("missing OP_POPUP_CREATE");
    assert_eq!(req.parent, parent_fwin);
    assert!(req.grab);
    assert_eq!(req.side, popup_side::BELOW);
    assert_eq!(req.align, popup_align::START);
    // Frozen spec (`docs/spec/peregrinus.md` §12.5 and `vaahana/docs/fenestra-wire-vaahana.md` §2):
    // `POPUP_OPEN` `anchor` and `(width, height)` travel on the FEN1 v2 wire in
    // **parent logical points**, matching `fresco-client::popup_create` directly even
    // when `scale_milli = 2000` (must NOT be divided by scale).
    for (i, (&actual, &expected)) in req.anchor.iter().zip([40.0, 28.0, 80.0, 24.0].iter()).enumerate() {
        assert!(
            (actual - expected).abs() < 1e-4,
            "POPUP_OPEN anchor[{i}] at 2x HiDPI must stay in parent logical points \
             (peregrinus.md §12.5, fenestra-wire-vaahana.md §2): expected {expected}, got {actual} \
             (full req.anchor={:?})",
            req.anchor
        );
    }
    assert_eq!(
        req.width, 200,
        "POPUP_OPEN width at 2x HiDPI must stay in parent logical points (peregrinus.md §12.5): \
         expected 200, got {}",
        req.width
    );
    assert_eq!(
        req.height, 160,
        "POPUP_OPEN height at 2x HiDPI must stay in parent logical points (peregrinus.md §12.5): \
         expected 160, got {}",
        req.height
    );

    // Fresco emits `Event::PopupPlaced` in parent logical points; wire `TAG_POPUP_EVENT`
    // must forward those exact parent logical points without multiplying by scale.
    mock.inject_popup_placed(PopupPlacedEvent {
        window_id: popup_fwin,
        x: 40.0,
        y: 52.0,
        width: 200.0,
        height: 160.0,
        side: popup_side::BELOW,
    });

    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        let _ = bridge.poll_fresco_events(&mut out, Instant::now());
        if decode_host_messages(&out)
            .unwrap()
            .iter()
            .any(|m| matches!(m, HostMessage::PopupEvent(PopupEvent::Placed { popup_id: 50, .. })))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let msgs = decode_host_messages(&out).unwrap();
    let placed = msgs
        .iter()
        .find_map(|m| match m {
            HostMessage::PopupEvent(PopupEvent::Placed {
                popup_id: 50,
                x,
                y,
                width,
                height,
                side,
            }) => Some((*x, *y, *width, *height, *side)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("expected TAG_POPUP_EVENT(Placed) for popup 50, got {msgs:?}"));
    assert!(
        (placed.0 - 40.0).abs() < 1e-4
            && (placed.1 - 52.0).abs() < 1e-4
            && (placed.2 - 200.0).abs() < 1e-4
            && (placed.3 - 160.0).abs() < 1e-4
            && placed.4 == popup_side::BELOW,
        "TAG_POPUP_EVENT(Placed) at 2x HiDPI must preserve parent logical points (40, 52, 200, 160, BELOW), got {placed:?}"
    );
}

#[test]
fn t1_fa4_03_bridge_default_window_preserved_across_popup_open() {
    let (mock, mut bridge) = spawn_bridge("t1-fa4-03", MockFrescodConfig::default()).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();
    let parent_fwin = bridge.ensure_window(1, 640, 480).unwrap();

    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 2,
                parent_window: 1,
                anchor: [10.0, 20.0, 60.0, 24.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 160,
                height: 120,
                grab: true,
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("TAG_POPUP_OPEN must succeed");

    let popup_fwin = bridge
        .fresco_window_id(2)
        .expect("popup 2 should map to a Fresco window id");
    assert_ne!(popup_fwin, parent_fwin);
    mock.clear_ops();

    // Emit scene frame to parent window 1 -> must route to parent_fwin!
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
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
    .expect("parent frame must succeed");

    // Emit scene frame to popup 2 -> must route to popup_fwin!
    send_frame_step(
        &mut bridge,
        2,
        1,
        1,
        160,
        120,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetRectRounded {
            node_id: 2,
            z: 0,
            x: 0.0,
            y: 0.0,
            w: 160.0,
            h: 120.0,
            radius: radius::MD,
            rgba: token("bg_elevated").light_srgb,
        }],
        &mut out,
    )
    .expect("popup frame must succeed");

    let ops = mock.wait_for_frame_end(2, Duration::from_secs(1));
    assert!(
        ops.iter().any(|o| o.target_window_id == parent_fwin
            && match &o.decoded {
                DecodedFrescoOp::SceneNodeRect { params, .. } => {
                    (params.w - 640.0).abs() < 1e-4 && (params.h - 480.0).abs() < 1e-4
                }
                _ => false,
            }),
        "parent scene op did not route to parent_fwin={parent_fwin}: {ops:?}"
    );
    assert!(
        ops.iter().any(|o| o.target_window_id == popup_fwin
            && match &o.decoded {
                DecodedFrescoOp::SceneNodeRect { params, .. } => {
                    (params.w - 160.0).abs() < 1e-4
                        && (params.h - 120.0).abs() < 1e-4
                        && (params.radius - radius::MD).abs() < 1e-4
                }
                _ => false,
            }),
        "popup scene op did not route to popup_fwin={popup_fwin}: {ops:?}"
    );
}

#[test]
fn t1_fa4_04_bridge_pointer_anchored_zero_area_popup_and_reposition() {
    let (mock, mut bridge) = spawn_bridge("t1-fa4-04", MockFrescodConfig::default()).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();
    let _ = bridge.ensure_window(1, 800, 600).unwrap();

    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 3,
                parent_window: 1,
                anchor: [120.5, 240.0, 0.0, 0.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 180,
                height: 140,
                grab: true,
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("zero-area pointer anchor POPUP_OPEN must succeed");

    bridge
        .handle_guest_message(
            GuestMessage::PopupPlace(PopupPlace {
                popup_id: 3,
                anchor: [160.0, 260.0, 0.0, 0.0],
                side: popup_side::RIGHT,
                align: popup_align::END,
                width: 220,
                height: 180,
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("TAG_POPUP_PLACE must succeed");

    let ops = mock.wait_until(Duration::from_secs(1), |ops| {
        ops.iter().any(|o| matches!(o.decoded, DecodedFrescoOp::PopupPlace(_)))
    });
    assert!(ops.iter().any(|o| matches!(
        &o.decoded,
        DecodedFrescoOp::PopupCreate { req, .. } if req.anchor[2] == 0.0 && req.anchor[3] == 0.0
    )));
    assert!(ops.iter().any(|o| matches!(
        &o.decoded,
        DecodedFrescoOp::PopupPlace(p) if p.width == 220 && p.height == 180 && p.side == popup_side::RIGHT
    )));
}

#[test]
fn t1_fa4_05_bridge_popup_close_and_dismissed_reasons() {
    let (mock, mut bridge) = spawn_bridge("t1-fa4-05", MockFrescodConfig::default()).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();
    let _ = bridge.ensure_window(1, 800, 600).unwrap();

    for (idx, reason) in [
        popup_dismiss::PRESS_OUTSIDE,
        popup_dismiss::FOCUS,
        popup_dismiss::PARENT,
    ]
    .into_iter()
    .enumerate()
    {
        let pid = 4 + idx as u32;
        bridge
            .handle_guest_message(
                GuestMessage::PopupOpen(PopupOpen {
                    popup_id: pid,
                    parent_window: 1,
                    anchor: [50.0, 50.0, 0.0, 0.0],
                    side: popup_side::BELOW,
                    align: popup_align::START,
                    width: 150,
                    height: 100,
                    grab: true,
                }),
                &mem,
                Some(&mut out),
                Instant::now(),
            )
            .expect("POPUP_OPEN must succeed");
        let pfwin = bridge.fresco_window_id(pid).expect("popup fresco id");
        out.clear();
        mock.inject_popup_dismissed(PopupDismissedEvent {
            window_id: pfwin,
            reason,
        });
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            let _ = bridge.poll_fresco_events(&mut out, Instant::now());
            if decode_host_messages(&out).unwrap().iter().any(|m| {
                matches!(
                    m,
                    HostMessage::PopupEvent(PopupEvent::Dismissed { popup_id, reason: r })
                    if *popup_id == pid && *r == reason
                )
            }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let msgs = decode_host_messages(&out).unwrap();
        assert!(
            msgs.iter().any(|m| matches!(
                m,
                HostMessage::PopupEvent(PopupEvent::Dismissed { popup_id, reason: r })
                if *popup_id == pid && *r == reason
            )),
            "missing PopupDismissed popup={pid} reason={reason} in {msgs:?}"
        );
    }

    // Open popup 7 and explicitly close it via TAG_POPUP_CLOSE -> OP_WINDOW_DESTROY.
    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 7,
                parent_window: 1,
                anchor: [50.0, 50.0, 0.0, 0.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 150,
                height: 100,
                grab: true,
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("POPUP_OPEN 7 must succeed");
    let p7_fwin = bridge.fresco_window_id(7).expect("popup 7 id");
    bridge
        .handle_guest_message(
            GuestMessage::PopupClose { popup_id: 7 },
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("POPUP_CLOSE must succeed");

    let ops = mock.wait_until(Duration::from_secs(1), |ops| {
        ops.iter().any(|o| matches!(
            &o.decoded,
            DecodedFrescoOp::WindowDestroy(d) if d.window_id == p7_fwin
        ))
    });
    assert!(ops.iter().any(|o| matches!(
        &o.decoded,
        DecodedFrescoOp::WindowDestroy(d) if d.window_id == p7_fwin
    )));
}

// ============================================================================
// FA5 — Live Appearance & Manifest `light-only` Override (5 tests)
// ============================================================================

#[test]
fn t1_fa5_01_wire_roundtrip_appearance_record() {
    for (scheme, hc, tsm, feats) in [
        (appearance_scheme::LIGHT, false, 0u32, FEATURE_SCENE_V2),
        (appearance_scheme::DARK, true, 1000u32, ALL_V2_FEATURES),
        (appearance_scheme::DARK, false, 1500u32, FEATURE_SCENE_V2 | FEATURE_APPEARANCE),
    ] {
        let a = Appearance {
            scheme,
            high_contrast: hc,
            accent: 0,
            text_size_milli: tsm,
            host_features: feats,
        };
        let bytes = a.encode().unwrap();
        assert_eq!(bytes.len(), 17);
        assert_eq!(Appearance::decode(&bytes).unwrap(), a);
    }
}

#[test]
fn t1_fa5_02_bridge_pushes_initial_appearance_on_connect() {
    let cfg = MockFrescodConfig {
        initial_appearance: AppearancePayload {
            scheme: APPEARANCE_DARK,
            high_contrast: false,
            accent: 0,
            text_size_milli: 1250,
        },
        ..MockFrescodConfig::default()
    };
    let (_mock, bridge) = spawn_bridge("t1-fa5-02", cfg).unwrap();
    let mut session = StreamBridgeSession::start(bridge, 1, 1).unwrap();

    let msgs = session.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Appearance(_)))
    });
    let first = msgs
        .first()
        .expect("bridge must push initial TAG_APPEARANCE before any guest frame");
    match first {
        HostMessage::Appearance(a) => {
            assert_eq!(a.scheme, appearance_scheme::DARK);
            assert_eq!(a.text_size_milli, 1250);
            assert_ne!(a.host_features & FEATURE_SCENE_V2, 0);
            assert_ne!(a.host_features & FEATURE_APPEARANCE, 0);
            assert_ne!(a.host_features & FEATURE_POPUPS, 0);
            assert_eq!(
                a.host_features & FEATURE_APP_MENU,
                0,
                "FEATURE_APP_MENU must not be advertised without ForumMenuClient"
            );
        }
        other => panic!("expected first host message to be Appearance, got {other:?}"),
    }
    let _ = session.finish();
}

#[test]
fn t1_fa5_03_bridge_live_light_dark_light_appearance_forwarding() {
    let (mock, mut bridge) = spawn_bridge("t1-fa5-03", MockFrescodConfig::default()).unwrap();
    let mut out = Vec::new();
    let _ = bridge.ensure_window(1, 640, 480).unwrap();

    // Deliver live Light -> Dark switch.
    mock.inject_appearance(AppearancePayload {
        scheme: APPEARANCE_DARK,
        high_contrast: false,
        accent: 0,
        text_size_milli: 1000,
    });
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        let _ = bridge.poll_fresco_events(&mut out, Instant::now());
        if decode_host_messages(&out).unwrap().iter().any(|m| {
            matches!(
                m,
                HostMessage::Appearance(a) if a.scheme == appearance_scheme::DARK
            )
        }) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(decode_host_messages(&out).unwrap().iter().any(|m| {
        matches!(m, HostMessage::Appearance(a) if a.scheme == appearance_scheme::DARK)
    }));

    // Guest re-renders Dark canvas #12161A.
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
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
            rgba: token("bg_canvas").dark_srgb,
        }],
        &mut out,
    )
    .expect("dark re-render frame must succeed");

    // Deliver live Dark -> Light restoration.
    out.clear();
    mock.inject_appearance(AppearancePayload {
        scheme: APPEARANCE_LIGHT,
        high_contrast: false,
        accent: 0,
        text_size_milli: 1000,
    });
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        let _ = bridge.poll_fresco_events(&mut out, Instant::now());
        if decode_host_messages(&out).unwrap().iter().any(|m| {
            matches!(
                m,
                HostMessage::Appearance(a) if a.scheme == appearance_scheme::LIGHT
            )
        }) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(decode_host_messages(&out).unwrap().iter().any(|m| {
        matches!(m, HostMessage::Appearance(a) if a.scheme == appearance_scheme::LIGHT)
    }));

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
    .expect("light restore frame must succeed");

    let ops = mock.wait_for_frame_end(2, Duration::from_secs(1));
    let rects: Vec<[f32; 4]> = ops
        .iter()
        .filter_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeRect { node_id: 1, params } => {
                Some([params.r, params.g, params.b, params.a])
            }
            _ => None,
        })
        .collect();
    assert!(rects
        .iter()
        .any(|c| approx_rgba(*c, token("bg_canvas").dark_linear(), 1e-4)));
    assert!(rects
        .iter()
        .any(|c| approx_rgba(*c, token("bg_canvas").light_linear(), 1e-4)));
}

#[test]
fn t1_fa5_04_manifest_appearance_follow_system_light_only_and_default() {
    let default_toml = base_manifest_toml("");
    let got_default = parse_manifest_appearance(&default_toml).expect("default manifest must parse");
    assert_eq!(
        got_default.as_deref(),
        Some("follow-system"),
        "omitted appearance must default to follow-system"
    );

    let follow_toml = base_manifest_toml("appearance = \"follow-system\"");
    let got_follow = parse_manifest_appearance(&follow_toml)
        .expect("appearance = \"follow-system\" must parse");
    assert_eq!(got_follow.as_deref(), Some("follow-system"));

    let light_toml = base_manifest_toml("appearance = \"light-only\"");
    let got_light = parse_manifest_appearance(&light_toml)
        .expect("appearance = \"light-only\" must parse");
    assert_eq!(got_light.as_deref(), Some("light-only"));
}

#[test]
fn t1_fa5_05_bridge_queries_live_frescod_appearance_light_vs_dark() {
    let (mock_l, bridge_l) = spawn_bridge(
        "t1-fa5-05-light",
        MockFrescodConfig {
            initial_appearance: AppearancePayload {
                scheme: APPEARANCE_LIGHT,
                high_contrast: false,
                accent: 0,
                text_size_milli: 1000,
            },
            ..MockFrescodConfig::default()
        },
    )
    .unwrap();
    let (mock_d, bridge_d) = spawn_bridge(
        "t1-fa5-05-dark",
        MockFrescodConfig {
            initial_appearance: AppearancePayload {
                scheme: APPEARANCE_DARK,
                high_contrast: true,
                accent: 0,
                text_size_milli: 1150,
            },
            ..MockFrescodConfig::default()
        },
    )
    .unwrap();

    let mut sl = StreamBridgeSession::start(bridge_l, 1, 1).unwrap();
    let mut sd = StreamBridgeSession::start(bridge_d, 1, 1).unwrap();

    let ml = sl.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Appearance(_)))
    });
    let md = sd.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Appearance(_)))
    });

    assert!(ml.iter().any(|m| matches!(
        m,
        HostMessage::Appearance(a) if a.scheme == appearance_scheme::LIGHT && !a.high_contrast
    )));
    assert!(md.iter().any(|m| matches!(
        m,
        HostMessage::Appearance(a)
            if a.scheme == appearance_scheme::DARK && a.high_contrast && a.text_size_milli == 1150
    )));
    let _ = sl.finish();
    let _ = sd.finish();
    assert!(mock_l
        .snapshot_ops()
        .iter()
        .any(|o| matches!(o.decoded, DecodedFrescoOp::AppearanceQuery)));
    assert!(mock_d
        .snapshot_ops()
        .iter()
        .any(|o| matches!(o.decoded, DecodedFrescoOp::AppearanceQuery)));
}

// ============================================================================
// FA6 — Forum App Menu Lifting + Graceful Fallback (5 tests)
// ============================================================================

#[test]
fn t1_fa6_01_wire_roundtrip_app_menu_and_picked() {
    let menu = AppMenuMessage {
        window: 1,
        app_name: "7-Zip FM".to_string(),
        sections: vec![
            AppMenuSection {
                title: "File".to_string(),
                items: vec![
                    AppMenuItem::Action {
                        label: "Open".to_string(),
                        enabled: true,
                    },
                    AppMenuItem::Separator,
                    AppMenuItem::Action {
                        label: "Exit".to_string(),
                        enabled: true,
                    },
                ],
            },
            AppMenuSection {
                title: "View".to_string(),
                items: vec![
                    AppMenuItem::Check {
                        label: "Toolbar".to_string(),
                        enabled: true,
                        checked: true,
                    },
                    AppMenuItem::Radio {
                        label: "Details".to_string(),
                        enabled: true,
                        checked: false,
                    },
                ],
            },
        ],
    };
    let bytes = menu.encode().unwrap();
    assert_eq!(AppMenuMessage::decode(&bytes).unwrap(), menu);

    // ClearAppMenu (`section_count = 0`).
    let clear = AppMenuMessage {
        window: 1,
        app_name: "7-Zip FM".to_string(),
        sections: vec![],
    };
    let clear_bytes = clear.encode().unwrap();
    assert_eq!(AppMenuMessage::decode(&clear_bytes).unwrap(), clear);

    let picked = AppMenuPicked {
        window: 1,
        menu: 0,
        index: 2,
    };
    let picked_bytes = picked.encode();
    assert_eq!(picked_bytes.len(), 12);
    assert_eq!(AppMenuPicked::decode(&picked_bytes).unwrap(), picked);
}

#[test]
fn t1_fa6_02_forum_menu_client_absent_socket_enoent_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("does-not-exist-forum-status.sock");
    assert!(
        ForumMenuClient::try_connect_path(&missing).is_none(),
        "absent forum-status.sock must return None cleanly"
    );
    let (_mock, bridge) = spawn_bridge("t1-fa6-02", MockFrescodConfig::default()).unwrap();
    assert!(!bridge.has_forum_menu());
}

#[test]
fn t1_fa6_03_live_forum_status_set_app_menu_and_picked_roundtrip() {
    let status = MockForumStatusServer::spawn(MockForumStatusMode::Normal).unwrap();
    let client = ForumMenuClient::try_connect_path(status.path())
        .expect("ForumMenuClient must connect to live mock forum-status.sock");
    assert!(client.is_available());

    let (_mock, bridge) =
        spawn_bridge_with_forum_menu("t1-fa6-03", MockFrescodConfig::default(), client).unwrap();
    assert!(bridge.has_forum_menu());

    let mut session = StreamBridgeSession::start(bridge, 1, 1).unwrap();
    let init = session.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Appearance(_)))
    });
    assert!(
        init.iter().any(|m| matches!(
            m,
            HostMessage::Appearance(a) if (a.host_features & FEATURE_APP_MENU) != 0
        )),
        "expected FEATURE_APP_MENU in initial TAG_APPEARANCE.host_features, got {init:?}"
    );

    session
        .send(&GuestMessage::AppMenu(AppMenuMessage {
            window: 1,
            app_name: "AkelPad".to_string(),
            sections: vec![AppMenuSection {
                title: "File".to_string(),
                items: vec![
                    AppMenuItem::Action {
                        label: "New".to_string(),
                        enabled: true,
                    },
                    AppMenuItem::Separator,
                    AppMenuItem::Action {
                        label: "Exit".to_string(),
                        enabled: true,
                    },
                ],
            }],
        }))
        .unwrap();

    let recorded = status.wait_for_recorded(1, Duration::from_secs(1));
    assert!(
        recorded.iter().any(|m| matches!(
            m,
            ToStatus::SetAppMenu { app_name, menus } if app_name == "AkelPad" && menus.len() == 1
        )),
        "mock forum-status.sock did not receive ToStatus::SetAppMenu: {recorded:?}"
    );

    status.inject_picked(0, 2);
    let picked = session.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::AppMenuPicked(_)))
    });
    assert!(
        picked.iter().any(|m| matches!(
            m,
            HostMessage::AppMenuPicked(AppMenuPicked {
                menu: 0,
                index: 2,
                ..
            })
        )),
        "expected HostMessage::AppMenuPicked(0, 2), got {picked:?}"
    );
    let _ = session.finish();
}

#[test]
fn t1_fa6_04_clear_app_menu_and_persistent_single_stream() {
    let status = MockForumStatusServer::spawn(MockForumStatusMode::Normal).unwrap();
    let client = ForumMenuClient::try_connect_path(status.path())
        .expect("ForumMenuClient must connect");
    let (_mock, mut bridge) =
        spawn_bridge_with_forum_menu("t1-fa6-04", MockFrescodConfig::default(), client).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();

    bridge
        .handle_guest_message(
            GuestMessage::AppMenu(AppMenuMessage {
                window: 1,
                app_name: "7zFM".to_string(),
                sections: vec![
                    AppMenuSection {
                        title: "File".to_string(),
                        items: vec![AppMenuItem::Action {
                            label: "Open".to_string(),
                            enabled: true,
                        }],
                    },
                    AppMenuSection {
                        title: "Edit".to_string(),
                        items: vec![AppMenuItem::Action {
                            label: "Copy".to_string(),
                            enabled: true,
                        }],
                    },
                ],
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("SetAppMenu must succeed");

    bridge
        .handle_guest_message(
            GuestMessage::AppMenu(AppMenuMessage {
                window: 1,
                app_name: "7zFM".to_string(),
                sections: vec![],
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("ClearAppMenu must succeed");

    let recorded = status.wait_for_recorded(2, Duration::from_secs(1));
    assert_eq!(status.connection_count(), 1, "must reuse persistent single Unix stream");
    assert!(matches!(recorded.first(), Some(ToStatus::SetAppMenu { .. })));
    assert!(matches!(recorded.get(1), Some(ToStatus::ClearAppMenu)));
}

#[test]
fn t1_fa6_05_lifted_menu_y0_vs_in_window_fallback_bar_offset() {
    // (a) With live forum-status.sock: FEATURE_APP_MENU set, lifted menu, client group y = 0.
    let status = MockForumStatusServer::spawn(MockForumStatusMode::Normal).unwrap();
    let client = ForumMenuClient::try_connect_path(status.path())
        .expect("ForumMenuClient must connect");
    let (mock_lifted, bridge_lifted) =
        spawn_bridge_with_forum_menu("t1-fa6-05-lifted", MockFrescodConfig::default(), client)
            .unwrap();
    let mut sess_lifted = StreamBridgeSession::start(bridge_lifted, 1, 1).unwrap();
    let init_lifted = sess_lifted.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Appearance(_)))
    });
    let app_lifted = init_lifted
        .iter()
        .find_map(|m| match m {
            HostMessage::Appearance(a) => Some(*a),
            _ => None,
        })
        .expect("missing initial Appearance in lifted session");
    assert_ne!(app_lifted.host_features & FEATURE_APP_MENU, 0);

    // Lift menu and draw client content starting at y = 0.0.
    sess_lifted
        .send(&GuestMessage::AppMenu(AppMenuMessage {
            window: 1,
            app_name: "App".to_string(),
            sections: vec![AppMenuSection {
                title: "File".to_string(),
                items: vec![AppMenuItem::Action {
                    label: "Quit".to_string(),
                    enabled: true,
                }],
            }],
        }))
        .unwrap();
    sess_lifted
        .send(&GuestMessage::Begin(FrameBegin {
            window: 1,
            epoch: 1,
            base: 0,
            version: 1,
            width: 640,
            height: 480,
            features: FEATURE_SCENE_V2 | FEATURE_APP_MENU,
        }))
        .unwrap();
    sess_lifted
        .send(&GuestMessage::Op(
            SceneOp::NodeSetGroup {
                node_id: 10,
                parent: None,
                order: 0,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                clip: None,
                opacity: 1.0,
                flags: 0,
            }
            .to_op_record()
            .unwrap(),
        ))
        .unwrap();
    sess_lifted.send(&GuestMessage::End { version: 1 }).unwrap();
    let _ = sess_lifted.read_until(Duration::from_millis(400), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Ack(_)))
    });
    let lifted_ops = mock_lifted.wait_for_frame_end(1, Duration::from_secs(1));
    let _ = sess_lifted.finish();
    assert!(!status.wait_for_recorded(1, Duration::from_secs(1)).is_empty());
    assert!(lifted_ops.iter().any(|o| matches!(
        &o.decoded,
        DecodedFrescoOp::SceneNodeGroup { params, .. } if params.transform[5] == 0.0
    )));

    // (b) Without forum-status.sock: FEATURE_APP_MENU absent -> in-window 28px bar + client y = 28.0.
    let (mock_fb, bridge_fb) = spawn_bridge("t1-fa6-05-fallback", MockFrescodConfig::default()).unwrap();
    let mut sess_fb = StreamBridgeSession::start(bridge_fb, 1, 1).unwrap();
    let init_fb = sess_fb.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Appearance(_)))
    });
    let app_fb = init_fb
        .iter()
        .find_map(|m| match m {
            HostMessage::Appearance(a) => Some(*a),
            _ => None,
        })
        .expect("missing initial Appearance in fallback session");
    assert_eq!(app_fb.host_features & FEATURE_APP_MENU, 0);

    sess_fb
        .send(&GuestMessage::Begin(FrameBegin {
            window: 1,
            epoch: 1,
            base: 0,
            version: 1,
            width: 640,
            height: 480,
            features: FEATURE_SCENE_V2,
        }))
        .unwrap();
    for sop in [
        SceneOp::NodeSetRectRounded {
            node_id: 1,
            z: 0,
            x: 0.0,
            y: 0.0,
            w: 640.0,
            h: metrics::MENU_ITEM_HEIGHT,
            radius: 0.0,
            rgba: token("bg_surface").light_srgb,
        },
        SceneOp::NodeSetGroup {
            node_id: 10,
            parent: None,
            order: 1,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, metrics::MENU_ITEM_HEIGHT],
            clip: None,
            opacity: 1.0,
            flags: 0,
        },
    ] {
        sess_fb
            .send(&GuestMessage::Op(sop.to_op_record().unwrap()))
            .unwrap();
    }
    sess_fb.send(&GuestMessage::End { version: 1 }).unwrap();
    let _ = sess_fb.read_until(Duration::from_millis(400), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Ack(_)))
    });
    let fb_ops = mock_fb.wait_for_frame_end(1, Duration::from_secs(1));
    let _ = sess_fb.finish();
    assert!(fb_ops.iter().any(|o| matches!(
        &o.decoded,
        DecodedFrescoOp::SceneNodeGroup { params, .. }
        if (params.transform[5] - metrics::MENU_ITEM_HEIGHT).abs() < 1e-4
    )));
}

// ============================================================================
// FA7 — Keyboard-Only Focus Ring & Caret (5 tests)
// ============================================================================

#[test]
fn t1_fa7_01_wire_roundtrip_focus_6b_legacy_and_7b_v2_cause() {
    let legacy = InputEvent::Focus {
        window: 1,
        focused: true,
        cause: focus_cause::UNKNOWN,
    };
    let b6 = legacy.encode().unwrap();
    assert_eq!(b6.len(), 6, "Focus with cause=UNKNOWN must encode as 6 B");
    assert_eq!(InputEvent::decode(&b6).unwrap(), legacy);

    for cause in [
        focus_cause::POINTER,
        focus_cause::KEYBOARD,
        focus_cause::PROGRAM,
        focus_cause::REMOTE,
    ] {
        let ev = InputEvent::Focus {
            window: 7,
            focused: true,
            cause,
        };
        let b7 = ev.encode().unwrap();
        assert_eq!(b7.len(), 7, "Focus with cause={cause} must encode as 7 B");
        assert_eq!(InputEvent::decode(&b7).unwrap(), ev);
    }
}

#[test]
fn t1_fa7_02_bridge_forwards_focus_changed_cause_to_guest() {
    let (_mock, mut bridge) = spawn_bridge("t1-fa7-02", MockFrescodConfig::default()).unwrap();
    let fwin = bridge.ensure_window(1, 640, 480).unwrap();
    let mut out = Vec::new();

    for cause in [fresco_focus_cause::KEYBOARD, fresco_focus_cause::POINTER] {
        bridge
            .dispatch_fresco_event(
                fresco_client::Event::FocusChanged {
                    window_id: fwin,
                    gained: true,
                    cause,
                },
                &mut out,
                Instant::now(),
            )
            .expect("dispatch_fresco_event(FocusChanged) must succeed");
    }

    let msgs = decode_host_messages(&out).unwrap();
    assert!(msgs.iter().any(|m| matches!(
        m,
        HostMessage::Input(InputEvent::Focus {
            window: 1,
            focused: true,
            cause: focus_cause::KEYBOARD
        })
    )));
    assert!(msgs.iter().any(|m| matches!(
        m,
        HostMessage::Input(InputEvent::Focus {
            window: 1,
            focused: true,
            cause: focus_cause::POINTER
        })
    )));
}

#[test]
fn t1_fa7_03_keyboard_focus_ring_vs_pointer_no_ring() {
    let (mock, mut bridge) = spawn_bridge("t1-fa7-03", MockFrescodConfig::default()).unwrap();
    let fwin = bridge.ensure_window(1, 400, 200).unwrap();
    let mut out = Vec::new();

    // Pointer focus -> guest sees cause=POINTER, emits button without focus ring.
    mock.inject_focus_changed(WindowFocusChangedEvent {
        window_id: fwin,
        gained: true,
        cause: fresco_focus_cause::POINTER,
    });
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        let _ = bridge.poll_fresco_events(&mut out, Instant::now());
        if !out.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let pointer_ev = decode_host_messages(&out).unwrap();
    assert!(pointer_ev.iter().any(|m| matches!(
        m,
        HostMessage::Input(InputEvent::Focus {
            cause: focus_cause::POINTER,
            ..
        })
    )));
    out.clear();

    let btn_body = SceneOp::NodeSetRectRounded {
        node_id: 10,
        z: 2,
        x: 40.0,
        y: 60.0,
        w: 96.0,
        h: metrics::BUTTON_HEIGHT_DEFAULT,
        radius: radius::SM,
        rgba: token("accent_fill").light_srgb,
    };
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        400,
        200,
        FEATURE_SCENE_V2,
        &[],
        &[btn_body.clone()],
        &mut out,
    )
    .expect("pointer-focus frame must succeed");

    let ops_ptr = mock.wait_for_frame_end(1, Duration::from_secs(1));
    let focus_ring_lin = token("focus_ring").light_linear();
    assert!(
        !ops_ptr.iter().any(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeRect { params, .. } => {
                approx_rgba([params.r, params.g, params.b, params.a], focus_ring_lin, 2e-3)
            }
            _ => false,
        }),
        "pointer focus must emit zero focus-ring nodes"
    );

    // Keyboard focus -> guest sees cause=KEYBOARD, emits +1px focus-ring + +3px accent-bg halo.
    mock.clear_ops();
    out.clear();
    mock.inject_focus_changed(WindowFocusChangedEvent {
        window_id: fwin,
        gained: true,
        cause: fresco_focus_cause::KEYBOARD,
    });
    let deadline = Instant::now() + Duration::from_millis(500);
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

    let kbd_ops = vec![
        // Outer +3px accent-bg halo
        SceneOp::NodeSetRectRounded {
            node_id: 8,
            z: 0,
            x: 40.0 - metrics::FOCUS_RING_HALO_OFFSET,
            y: 60.0 - metrics::FOCUS_RING_HALO_OFFSET,
            w: 96.0 + 2.0 * metrics::FOCUS_RING_HALO_OFFSET,
            h: metrics::BUTTON_HEIGHT_DEFAULT + 2.0 * metrics::FOCUS_RING_HALO_OFFSET,
            radius: radius::SM + metrics::FOCUS_RING_HALO_OFFSET,
            rgba: token("accent_bg").light_srgb,
        },
        // Inner +1px focus-ring stroke
        SceneOp::NodeSetRectRounded {
            node_id: 9,
            z: 1,
            x: 40.0 - metrics::FOCUS_RING_STROKE_OFFSET,
            y: 60.0 - metrics::FOCUS_RING_STROKE_OFFSET,
            w: 96.0 + 2.0 * metrics::FOCUS_RING_STROKE_OFFSET,
            h: metrics::BUTTON_HEIGHT_DEFAULT + 2.0 * metrics::FOCUS_RING_STROKE_OFFSET,
            radius: radius::SM + metrics::FOCUS_RING_STROKE_OFFSET,
            rgba: token("focus_ring").light_srgb,
        },
        btn_body,
    ];
    send_frame_step(
        &mut bridge,
        1,
        1,
        2,
        400,
        200,
        FEATURE_SCENE_V2,
        &[],
        &kbd_ops,
        &mut out,
    )
    .expect("keyboard-focus frame must succeed");

    let ops_kbd = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert!(ops_kbd.iter().any(|o| match &o.decoded {
        DecodedFrescoOp::SceneNodeRect { params, .. } => {
            approx_rgba([params.r, params.g, params.b, params.a], focus_ring_lin, 2e-3)
                && (params.radius - 7.0).abs() < 1e-4
        }
        _ => false,
    }));
    assert!(ops_kbd.iter().any(|o| match &o.decoded {
        DecodedFrescoOp::SceneNodeRect { params, .. } => {
            approx_rgba(
                [params.r, params.g, params.b, params.a],
                token("accent_bg").light_linear(),
                2e-3,
            ) && (params.radius - 9.0).abs() < 1e-4
        }
        _ => false,
    }));
}

#[test]
fn t1_fa7_04_single_focus_ring_invariant_across_tab_cycle() {
    let (mock, mut bridge) = spawn_bridge("t1-fa7-04", MockFrescodConfig::default()).unwrap();
    let fwin = bridge.ensure_window(1, 500, 200).unwrap();
    let controls: [(f32, f32, f32, f32, f32); 3] = [
        (20.0, 20.0, 96.0, 32.0, radius::SM),
        (140.0, 20.0, 180.0, 32.0, radius::XS),
        (340.0, 28.0, 16.0, 16.0, radius::XS),
    ];
    let focus_lin = token("focus_ring").light_linear();

    for (step, &(fx, fy, fw, fh, fr)) in controls.iter().enumerate() {
        let mut out = Vec::new();
        mock.clear_ops();
        mock.inject_key(InputKeyEvent {
            window_id: fwin,
            hid_usage: 0x2B, // HID Tab
            pressed: true,
            modifiers: 0,
            activation: [0u8; 16],
            repeat: false,
        });
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            let _ = bridge.poll_fresco_events(&mut out, Instant::now());
            if decode_host_messages(&out).unwrap().iter().any(|m| {
                matches!(
                    m,
                    HostMessage::Input(InputEvent::Key {
                        window: 1,
                        usage: 0x2B,
                        pressed: true,
                        ..
                    })
                )
            }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let key_msgs = decode_host_messages(&out).unwrap();
        assert!(
            key_msgs.iter().any(|m| matches!(
                m,
                HostMessage::Input(InputEvent::Key {
                    window: 1,
                    usage: 0x2B,
                    pressed: true,
                    modifiers: 0,
                })
            )),
            "expected HID Tab (0x2B) InputEvent::Key on Tab step {step}, got {key_msgs:?}"
        );

        let mut ops = Vec::new();
        // Single active focus ring on the currently focused control.
        ops.push(SceneOp::NodeSetRectRounded {
            node_id: 90,
            z: 0,
            x: fx - 1.0,
            y: fy - 1.0,
            w: fw + 2.0,
            h: fh + 2.0,
            radius: fr + 1.0,
            rgba: token("focus_ring").light_srgb,
        });
        for (idx, &(cx, cy, cw, ch, cr)) in controls.iter().enumerate() {
            ops.push(SceneOp::NodeSetRectRounded {
                node_id: 100 + idx as u32,
                z: 1,
                x: cx,
                y: cy,
                w: cw,
                h: ch,
                radius: cr,
                rgba: token("bg_elevated").light_srgb,
            });
        }
        send_frame_step(
            &mut bridge,
            1,
            1,
            (step + 1) as u64,
            500,
            200,
            FEATURE_SCENE_V2,
            &[],
            &ops,
            &mut out,
        )
        .expect("tab step frame must succeed");

        let rec = mock.wait_for_frame_end(1, Duration::from_secs(1));
        let ring_count = rec
            .iter()
            .filter(|o| match &o.decoded {
                DecodedFrescoOp::SceneNodeRect { params, .. } => {
                    approx_rgba([params.r, params.g, params.b, params.a], focus_lin, 2e-3)
                }
                _ => false,
            })
            .count();
        assert_eq!(ring_count, 1, "exactly 1 focus ring on Tab step {step}");
    }
}

#[test]
fn t1_fa7_05_caret_1_5px_accent_fg_and_selection_bg_vs_idle() {
    let (mock, mut bridge) = spawn_bridge("t1-fa7-05", MockFrescodConfig::default()).unwrap();
    let fwin = bridge.ensure_window(1, 400, 120).unwrap();
    let mut out = Vec::new();

    // Focused EDIT: 1.5px accent-fg caret + selection-bg.
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        400,
        120,
        FEATURE_SCENE_V2,
        &[],
        &[
            SceneOp::NodeSetRectRounded {
                node_id: 20,
                z: 1,
                x: 24.0,
                y: 44.0,
                w: 84.0,
                h: 20.0,
                radius: 0.0,
                rgba: token("selection_bg").light_srgb,
            },
            SceneOp::NodeSetRectRounded {
                node_id: 21,
                z: 2,
                x: 108.0,
                y: 44.0,
                w: metrics::CARET_WIDTH,
                h: 20.0,
                radius: 0.0,
                rgba: token("accent_fg").light_srgb,
            },
        ],
        &mut out,
    )
    .expect("focused EDIT frame must succeed");

    let ops1 = mock.wait_for_frame_end(1, Duration::from_secs(1));
    let caret_fresco_id = ops1
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeRect { node_id, params }
                if (params.w - 1.5).abs() < 1e-4
                    && approx_rgba(
                        [params.r, params.g, params.b, params.a],
                        token("accent_fg").light_linear(),
                        2e-3,
                    ) =>
            {
                Some(*node_id)
            }
            _ => None,
        })
        .expect("missing 1.5px accent-fg caret rect");

    // Unfocus window -> caret cleared and selection switches to selection-idle.
    mock.clear_ops();
    out.clear();
    bridge
        .dispatch_fresco_event(
            fresco_client::Event::FocusChanged {
                window_id: fwin,
                gained: false,
                cause: fresco_focus_cause::POINTER,
            },
            &mut out,
            Instant::now(),
        )
        .unwrap();
    assert!(decode_host_messages(&out).unwrap().iter().any(|m| matches!(
        m,
        HostMessage::Input(InputEvent::Focus { focused: false, .. })
    )));

    send_frame_step(
        &mut bridge,
        1,
        1,
        2,
        400,
        120,
        FEATURE_SCENE_V2,
        &[],
        &[
            SceneOp::NodeClear { node_id: 21 },
            SceneOp::NodeSetRectRounded {
                node_id: 20,
                z: 1,
                x: 24.0,
                y: 44.0,
                w: 84.0,
                h: 20.0,
                radius: 0.0,
                rgba: token("selection_idle").light_srgb,
            },
        ],
        &mut out,
    )
    .expect("unfocused EDIT frame must succeed");

    let ops2 = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert!(ops2.iter().any(|o| matches!(
        &o.decoded,
        DecodedFrescoOp::SceneNodeClear(c) if c.node_id == caret_fresco_id
    )));
    assert!(ops2.iter().any(|o| match &o.decoded {
        DecodedFrescoOp::SceneNodeRect { params, .. } => {
            approx_rgba(
                [params.r, params.g, params.b, params.a],
                token("selection_idle").light_linear(),
                2e-3,
            )
        }
        _ => false,
    }));
}

// ============================================================================
// FA8 — Hybrid Vector + TEXTURE_XF Fallback (5 tests)
// ============================================================================

#[test]
fn t1_fa8_01_wire_roundtrip_texture_xf_and_xbgr8_swizzle() {
    let tx = SceneOp::NodeSetTextureXf {
        node_id: 88,
        slot_id: 3,
        transform: [1.0, 0.0, 0.0, 1.0, 12.0, 34.0],
        w: 128.0,
        h: 96.0,
        uv_rect: [0.25, 0.5, 0.75, 1.0],
        opacity: 0.9,
        clip: Some([0.0, 0.0, 640.0, 480.0]),
    };
    let bytes = tx.encode().unwrap();
    assert_eq!(bytes.len(), 79);
    assert_eq!(SceneOp::decode(&bytes).unwrap(), tx);

    let xbgr = vec![0x11, 0x22, 0x33, 0x00, 0xAA, 0xBB, 0xCC, 0x42];
    let rgba = convert_to_rgba8(&xbgr, 2, 1, 8, PixelFormat::Xbgr8).unwrap();
    assert_eq!(rgba, vec![0x11, 0x22, 0x33, 0xFF, 0xAA, 0xBB, 0xCC, 0xFF]);
}

#[test]
fn t1_fa8_02_bridge_texture_xf_translates_with_uv_rect_and_clip() {
    let (mock, mut bridge) = spawn_bridge("t1-fa8-02", MockFrescodConfig::default()).unwrap();
    let mut out = Vec::new();
    let (blob, slot_op) = make_solid_slot_blob(1, 16, 16, [0x40, 0x50, 0x60, 0xFF]);

    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        320,
        240,
        FEATURE_SCENE_V2,
        &[blob],
        &[
            slot_op,
            SceneOp::NodeSetTextureXf {
                node_id: 42,
                slot_id: 1,
                transform: [1.0, 0.0, 0.0, 1.0, 10.0, 20.0],
                w: 160.0,
                h: 120.0,
                uv_rect: [0.1, 0.2, 0.6, 0.8],
                opacity: 0.9,
                clip: Some([0.0, 0.0, 320.0, 240.0]),
            },
        ],
        &mut out,
    )
    .expect("NODE_SET_TEXTURE_XF must succeed");

    let ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    let uploaded_slot = ops
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SlotSet(s) => Some(s.slot_id),
            _ => None,
        })
        .expect("missing OP_SLOT_SET");
    assert!(ops.iter().any(|o| matches!(
        &o.decoded,
        DecodedFrescoOp::SceneNodeTextureXf { params, .. }
        if params.slot_id == uploaded_slot
            && (params.uv_rect[0] - 0.1).abs() < 1e-5
            && (params.uv_rect[3] - 0.8).abs() < 1e-5
            && (params.opacity - 0.9).abs() < 1e-5
            && params.clip == Some([0.0, 0.0, 320.0, 240.0])
    )));
}

#[test]
fn t1_fa8_03_hybrid_single_slot_uv_slice_preserves_z_order() {
    let (mock, mut bridge) = spawn_bridge("t1-fa8-03", MockFrescodConfig::default()).unwrap();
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
        .expect("FONT_OPEN must succeed");
    let font_id = decode_host_messages(&out)
        .unwrap()
        .into_iter()
        .find_map(|m| match m {
            HostMessage::FontReply(r) => Some(r.font_id),
            _ => None,
        })
        .unwrap();
    out.clear();

    let (blob, slot_op) = make_solid_slot_blob(1, 32, 32, [0xF2, 0xF4, 0xF6, 0xFF]);
    let ops = vec![
        slot_op,
        SceneOp::NodeSetGroup {
            node_id: 1,
            parent: None,
            order: 0,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            clip: None,
            opacity: 1.0,
            flags: 0,
        },
        // Native vector button (order 0)
        SceneOp::NodeSetRectRounded {
            node_id: 10,
            z: 0,
            x: 8.0,
            y: 8.0,
            w: 96.0,
            h: 32.0,
            radius: radius::SM,
            rgba: token("bg_elevated").light_srgb,
        },
        SceneOp::NodePlace {
            node_id: 10,
            parent: Some(1),
            order: 0,
        },
        // Custom WM_PAINT canvas UV slice of the single base slot (order 1)
        SceneOp::NodeSetTextureXf {
            node_id: 11,
            slot_id: 1,
            transform: [1.0, 0.0, 0.0, 1.0, 8.0, 48.0],
            w: 200.0,
            h: 120.0,
            uv_rect: [0.0, 0.25, 0.75, 0.875],
            opacity: 1.0,
            clip: None,
        },
        SceneOp::NodePlace {
            node_id: 11,
            parent: Some(1),
            order: 1,
        },
        // Native STATIC text overlay (order 2)
        SceneOp::NodeSetTextRun {
            node_id: 12,
            font_id,
            size_px: 13.0,
            weight: 400,
            x: 16.0,
            y: 56.0,
            rgba: token("text_primary").light_srgb,
            text: "Overlay".to_string(),
        },
        SceneOp::NodePlace {
            node_id: 12,
            parent: Some(1),
            order: 2,
        },
    ];
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        320,
        240,
        FEATURE_SCENE_V2,
        &[blob],
        &ops,
        &mut out,
    )
    .expect("hybrid single-slot frame must succeed");

    let recorded = mock.wait_for_frame_end(1, Duration::from_secs(1));
    let slot_sets = recorded
        .iter()
        .filter(|o| matches!(o.decoded, DecodedFrescoOp::SlotSet(_)))
        .count();
    assert_eq!(slot_sets, 1, "hybrid fallback must upload only 1 base texture slot");

    let rect_nid = recorded
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeRect { node_id, .. } => Some(*node_id),
            _ => None,
        })
        .expect("missing native button rect");
    let tex_nid = recorded
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeTextureXf { node_id, .. } => Some(*node_id),
            _ => None,
        })
        .expect("missing custom TEXTURE_XF node");
    let text_nid = recorded
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::TextRunInstall(t) => Some(t.node_id),
            _ => None,
        })
        .expect("missing STATIC text run node");
    let order_of = |nid: u32| {
        recorded
            .iter()
            .find_map(|o| match &o.decoded {
                DecodedFrescoOp::SceneNodePlace { node_id, params } if *node_id == nid => {
                    Some(params.order)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing PlaceParams for mapped node {nid}"))
    };
    assert!(order_of(rect_nid) < order_of(tex_nid) && order_of(tex_nid) < order_of(text_nid));
}

#[test]
fn t1_fa8_04_owner_draw_and_native_sibling_controls_coexist() {
    let (mock, mut bridge) = spawn_bridge("t1-fa8-04", MockFrescodConfig::default()).unwrap();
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
        .expect("FONT_OPEN must succeed");
    let font_id = decode_host_messages(&out)
        .unwrap()
        .into_iter()
        .find_map(|m| match m {
            HostMessage::FontReply(r) => Some(r.font_id),
            _ => None,
        })
        .unwrap();
    out.clear();

    let (blob, slot_op) = make_solid_slot_blob(1, 16, 16, [0xE4, 0xE8, 0xEC, 0xFF]);
    let ops = vec![
        slot_op,
        SceneOp::NodeSetGroup {
            node_id: 100,
            parent: None,
            order: 0,
            transform: [1.0, 0.0, 0.0, 1.0, 16.0, 16.0],
            clip: None,
            opacity: 1.0,
            flags: 0,
        },
        SceneOp::NodeSetRectRounded {
            node_id: 101,
            z: 0,
            x: 0.0,
            y: 0.0,
            w: 96.0,
            h: 32.0,
            radius: radius::SM,
            rgba: token("accent_fill").light_srgb,
        },
        SceneOp::NodeSetTextRun {
            node_id: 102,
            font_id,
            size_px: 15.0,
            weight: 500,
            x: 16.0,
            y: 8.0,
            rgba: token("text_on_accent").light_srgb,
            text: "Native".to_string(),
        },
        SceneOp::NodeSetGroup {
            node_id: 200,
            parent: None,
            order: 1,
            transform: [1.0, 0.0, 0.0, 1.0, 128.0, 16.0],
            clip: None,
            opacity: 1.0,
            flags: 0,
        },
        SceneOp::NodeSetTextureXf {
            node_id: 201,
            slot_id: 1,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            w: 96.0,
            h: 32.0,
            uv_rect: [0.25, 0.0, 0.75, 0.5],
            opacity: 1.0,
            clip: None,
        },
    ];
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        300,
        100,
        FEATURE_SCENE_V2,
        &[blob],
        &ops,
        &mut out,
    )
    .expect("native + owner-draw sibling frame must succeed");

    let recorded = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert!(recorded.iter().any(|o| matches!(
        o.decoded,
        DecodedFrescoOp::SceneNodeRect { ref params, .. } if (params.radius - radius::SM).abs() < 1e-4
    )));
    assert!(recorded.iter().any(|o| matches!(
        o.decoded,
        DecodedFrescoOp::TextRunInstall(ref t) if t.text == "Native"
    )));
    assert!(recorded.iter().any(|o| matches!(
        o.decoded,
        DecodedFrescoOp::SceneNodeTextureXf { ref params, .. } if (params.uv_rect[0] - 0.25).abs() < 1e-5
    )));
}

#[test]
fn t1_fa8_05_toolbar_imagelist_texture_xf_with_native_progress_statusbar() {
    let (mock, mut bridge) = spawn_bridge("t1-fa8-05", MockFrescodConfig::default()).unwrap();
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
        .expect("FONT_OPEN must succeed");
    let font_id = decode_host_messages(&out)
        .unwrap()
        .into_iter()
        .find_map(|m| match m {
            HostMessage::FontReply(r) => Some(r.font_id),
            _ => None,
        })
        .unwrap();
    out.clear();

    let (atlas_blob, slot_op) = make_solid_slot_blob(1, 64, 16, [0x5A, 0x63, 0x6C, 0xFF]);
    let mut ops = vec![
        slot_op,
        // 40px toolbar chrome
        SceneOp::NodeSetRectRounded {
            node_id: 1,
            z: 0,
            x: 0.0,
            y: 0.0,
            w: 640.0,
            h: metrics::TOOLBAR_HEIGHT,
            radius: 0.0,
            rgba: token("bg_surface").light_srgb,
        },
    ];
    // 4 ImageList icons sliced from 1 atlas slot
    for i in 0..4u32 {
        let u0 = (i as f32) * 0.25;
        ops.push(SceneOp::NodeSetTextureXf {
            node_id: 10 + i,
            slot_id: 1,
            transform: [1.0, 0.0, 0.0, 1.0, 12.0 + (i as f32) * 44.0, 10.0],
            w: 20.0,
            h: 20.0,
            uv_rect: [u0, 0.0, u0 + 0.25, 1.0],
            opacity: 1.0,
            clip: None,
        });
    }
    // 4px pill progress bar (accent-mark on bg-surface)
    ops.push(SceneOp::NodeSetRectRounded {
        node_id: 20,
        z: 1,
        x: 16.0,
        y: 200.0,
        w: 240.0,
        h: 4.0,
        radius: radius::PILL,
        rgba: token("bg_surface").light_srgb,
    });
    ops.push(SceneOp::NodeSetRectRounded {
        node_id: 21,
        z: 2,
        x: 16.0,
        y: 200.0,
        w: 144.0,
        h: 4.0,
        radius: radius::PILL,
        rgba: token("accent_mark").light_srgb,
    });
    // 28px status bar
    ops.push(SceneOp::NodeSetRectRounded {
        node_id: 30,
        z: 1,
        x: 0.0,
        y: 372.0,
        w: 640.0,
        h: metrics::STATUS_BAR_HEIGHT,
        radius: 0.0,
        rgba: token("bg_surface").light_srgb,
    });
    ops.push(SceneOp::NodeSetTextRun {
        node_id: 31,
        font_id,
        size_px: 13.0,
        weight: 400,
        x: 12.0,
        y: 378.0,
        rgba: token("text_secondary").light_srgb,
        text: "4 objects selected".to_string(),
    });

    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        640,
        400,
        FEATURE_SCENE_V2,
        &[atlas_blob],
        &ops,
        &mut out,
    )
    .expect("comctl32 toolbar+progress+statusbar frame must succeed");

    let recorded = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert_zero_forbidden_win_blue(&recorded);
    assert_eq!(
        recorded
            .iter()
            .filter(|o| matches!(o.decoded, DecodedFrescoOp::SlotSet(_)))
            .count(),
        1
    );
    assert_eq!(
        recorded
            .iter()
            .filter(|o| matches!(o.decoded, DecodedFrescoOp::SceneNodeTextureXf { .. }))
            .count(),
        4
    );
    assert!(recorded.iter().any(|o| matches!(
        &o.decoded,
        DecodedFrescoOp::SceneNodeRect { params, .. }
        if (params.radius - radius::PILL).abs() < 1e-2
            && (params.h - 4.0).abs() < 1e-4
            && (params.w - 144.0).abs() < 1e-4
    )));
}

// ============================================================================
// FA9 — Hostile-Input Robustness & Invariants I1–I6 (5 tests)
// ============================================================================

#[test]
fn t1_fa9_01_reserved_vaahana_tags_and_unknown_opcodes_rejected() {
    for reserved_tag in [
        tag::GPU_SURFACE,
        tag::FULLSCREEN,
        tag::SHADER_PROGRESS,
        0u8,
        23u8,
        0xFFu8,
    ] {
        let rec = Record::new(reserved_tag, vec![0u8; 8]).unwrap();
        let err = GuestMessage::decode_record(rec).unwrap_err();
        assert!(
            matches!(err, WireError::UnknownTag(t) if t == reserved_tag),
            "tag {reserved_tag} should return UnknownTag, got {err:?}"
        );
    }

    let bad_op = OpRecord {
        op: 0x001D,
        payload: vec![0u8; 16],
    };
    assert!(matches!(
        bad_op.decode_scene_op(),
        Err(WireError::InvalidField(_))
    ));
}

#[test]
fn t1_fa9_02_pre_allocation_oom_defense_on_hostile_counts() {
    // 1. Oversized record > MAX_RECORD_BYTES.
    let mut over = Vec::new();
    over.extend_from_slice(&((MAX_RECORD_BYTES as u32) + 1).to_le_bytes());
    over.push(tag::OP);
    let mut cur = std::io::Cursor::new(over);
    assert!(matches!(
        peregrinus_wire::read_record(&mut cur),
        Err(WireError::RecordLength(_))
    ));

    // 2. Hostile verb_count = u32::MAX in NODE_SET_FILL (truncated body).
    let mut fill_bad = Vec::new();
    fill_bad.extend_from_slice(&op::NODE_SET_FILL.to_le_bytes());
    fill_bad.extend_from_slice(&1u32.to_le_bytes()); // node_id
    fill_bad.push(0); // rule
    for v in [1.0f32, 0.0, 0.0, 1.0, 0.0, 0.0] {
        fill_bad.extend_from_slice(&v.to_le_bytes());
    }
    fill_bad.extend_from_slice(&1.0f32.to_le_bytes()); // opacity
    fill_bad.push(0); // has_clip
    fill_bad.extend_from_slice(&[0u8; 16]); // clip
    fill_bad.push(0); // Solid
    fill_bad.extend_from_slice(&[0xFF; 4]); // rgba
    fill_bad.extend_from_slice(&u32::MAX.to_le_bytes()); // verb_count = 0xFFFF_FFFF
    assert!(SceneOp::decode(&fill_bad).is_err());

    // 3. Hostile text_len = u32::MAX in NODE_SET_TEXT_RUN.
    let mut text_bad = Vec::new();
    text_bad.extend_from_slice(&op::NODE_SET_TEXT_RUN.to_le_bytes());
    text_bad.extend_from_slice(&1u32.to_le_bytes());
    text_bad.extend_from_slice(&1u32.to_le_bytes());
    text_bad.extend_from_slice(&14.0f32.to_le_bytes());
    text_bad.extend_from_slice(&400u16.to_le_bytes());
    text_bad.extend_from_slice(&0.0f32.to_le_bytes());
    text_bad.extend_from_slice(&0.0f32.to_le_bytes());
    text_bad.extend_from_slice(&[0x18, 0x1C, 0x20, 0xFF]);
    text_bad.extend_from_slice(&u32::MAX.to_le_bytes());
    assert!(SceneOp::decode(&text_bad).is_err());

    // 4. Hostile name_len = u16::MAX in FONT_OPEN.
    let mut fo_bad = Vec::new();
    fo_bad.extend_from_slice(&1u32.to_le_bytes());
    fo_bad.extend_from_slice(&u16::MAX.to_le_bytes());
    assert!(FontOpen::decode(&fo_bad).is_err());

    // 5. Hostile section_count = 255 in APP_MENU.
    let mut am_bad = Vec::new();
    am_bad.extend_from_slice(&1u32.to_le_bytes());
    am_bad.extend_from_slice(&0u16.to_le_bytes()); // app_name_len = 0
    am_bad.push(255u8); // section_count = 255
    assert!(AppMenuMessage::decode(&am_bad).is_err());
    let _ = app_menu_flags::ENABLED;
}

#[test]
fn t1_fa9_03_bridge_atomic_frame_abort_on_mid_frame_invalid_op() {
    let (mock, mut bridge) = spawn_bridge("t1-fa9-03", MockFrescodConfig::default()).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();
    let now = Instant::now();

    // Frame v=1: valid rect followed by invalid TEXT_RUN referencing unopened font_id=9999.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(FrameBegin {
                window: 1,
                epoch: 1,
                base: 0,
                version: 1,
                width: 320,
                height: 240,
                features: FEATURE_SCENE_V2,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("BEGIN v=1 must succeed");
    bridge
        .handle_guest_message(
            GuestMessage::Op(
                SceneOp::NodeSetRectRounded {
                    node_id: 1,
                    z: 0,
                    x: 0.0,
                    y: 0.0,
                    w: 100.0,
                    h: 32.0,
                    radius: radius::SM,
                    rgba: token("bg_canvas").light_srgb,
                }
                .to_op_record()
                .unwrap(),
            ),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("valid rect op in v=1 must succeed");

    let bad_res = bridge.handle_guest_message(
        GuestMessage::Op(
            SceneOp::NodeSetTextRun {
                node_id: 2,
                font_id: 9999, // never opened
                size_px: 14.0,
                weight: 400,
                x: 8.0,
                y: 8.0,
                rgba: token("text_primary").light_srgb,
                text: "Invalid font".to_string(),
            }
            .to_op_record()
            .unwrap(),
        ),
        &mem,
        Some(&mut out),
        now,
    );
    assert!(
        bad_res.is_err(),
        "TEXT_RUN with unopened font_id=9999 must be rejected"
    );

    // Subsequent valid frame v=2 must still commit cleanly.
    out.clear();
    mock.clear_ops();
    send_frame_step(
        &mut bridge,
        1,
        1,
        2,
        320,
        240,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetRectRounded {
            node_id: 3,
            z: 0,
            x: 10.0,
            y: 10.0,
            w: 120.0,
            h: 32.0,
            radius: radius::SM,
            rgba: token("accent_fill").light_srgb,
        }],
        &mut out,
    )
    .expect("subsequent valid frame v=2 must commit cleanly after abort");

    let msgs = decode_host_messages(&out).unwrap();
    assert!(msgs
        .iter()
        .any(|m| matches!(m, HostMessage::Ack(Ack::Holds { version: 2, .. }))));
}

#[test]
fn t1_fa9_04_frozen_v2_cap_constants_and_off_limits_invariants() {
    assert_eq!(MAX_V2_NODES_PER_WINDOW, 16_384);
    assert_eq!(MAX_V2_GROUPS_PER_WINDOW, 4_096);
    assert_eq!(MAX_V2_GROUP_DEPTH, 32);
    assert_eq!(MAX_V2_FONTS_PER_CONN, 64);
    assert_eq!(MAX_V2_POPUPS_PER_CONN, 16);

    // Verify this E2E crate itself carries MIT license and does not pull pergola.
    let cargo_toml = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"));
    assert!(cargo_toml.contains("license = \"MIT\""));
    assert!(
        !cargo_toml.contains("pergola ="),
        "e2e-scenegraph must not add pergola as a Cargo dependency"
    );
}

#[test]
fn t1_fa9_05_concurrent_bridges_isolated_zero_crosstalk_invariant_i4_i5() {
    let (mock_a, mut bridge_a) = spawn_bridge(
        "t1-fa9-05-app-a",
        MockFrescodConfig {
            initial_appearance: AppearancePayload {
                scheme: APPEARANCE_LIGHT,
                high_contrast: false,
                accent: 0,
                text_size_milli: 1000,
            },
            first_window_id: 10,
            ..MockFrescodConfig::default()
        },
    )
    .unwrap();
    let (mock_b, mut bridge_b) = spawn_bridge(
        "t1-fa9-05-app-b",
        MockFrescodConfig {
            initial_appearance: AppearancePayload {
                scheme: APPEARANCE_DARK,
                high_contrast: false,
                accent: 0,
                text_size_milli: 1000,
            },
            first_window_id: 50,
            ..MockFrescodConfig::default()
        },
    )
    .unwrap();

    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out_a = Vec::new();
    let mut out_b = Vec::new();

    // Open distinct fonts and render distinct colors on each bridge concurrently.
    bridge_a
        .handle_guest_message(
            GuestMessage::FontOpen(FontOpen {
                req_id: 1,
                name: font_alias::SANS.to_string(),
            }),
            &mem,
            Some(&mut out_a),
            Instant::now(),
        )
        .expect("bridge A FONT_OPEN");
    bridge_b
        .handle_guest_message(
            GuestMessage::FontOpen(FontOpen {
                req_id: 1,
                name: font_alias::MONO.to_string(),
            }),
            &mem,
            Some(&mut out_b),
            Instant::now(),
        )
        .expect("bridge B FONT_OPEN");

    send_frame_step(
        &mut bridge_a,
        1,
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
        &mut out_a,
    )
    .expect("bridge A frame");

    send_frame_step(
        &mut bridge_b,
        1,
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
            rgba: token("bg_canvas").dark_srgb,
        }],
        &mut out_b,
    )
    .expect("bridge B frame");

    let ops_a = mock_a.wait_for_frame_end(1, Duration::from_secs(1));
    let ops_b = mock_b.wait_for_frame_end(1, Duration::from_secs(1));
    assert!(ops_a.iter().all(|o| o.op != control::OP_FONT_OPEN || matches!(
        &o.decoded,
        DecodedFrescoOp::FontOpen { req, .. } if req.name == font_alias::SANS
    )));
    assert!(ops_b.iter().all(|o| o.op != control::OP_FONT_OPEN || matches!(
        &o.decoded,
        DecodedFrescoOp::FontOpen { req, .. } if req.name == font_alias::MONO
    )));
    assert!(ops_a.iter().any(|o| match &o.decoded {
        DecodedFrescoOp::SceneNodeRect { params, .. } => {
            approx_rgba(
                [params.r, params.g, params.b, params.a],
                token("bg_canvas").light_linear(),
                1e-4,
            )
        }
        _ => false,
    }));
    assert!(ops_b.iter().any(|o| match &o.decoded {
        DecodedFrescoOp::SceneNodeRect { params, .. } => {
            approx_rgba(
                [params.r, params.g, params.b, params.a],
                token("bg_canvas").dark_linear(),
                1e-4,
            )
        }
        _ => false,
    }));
}

// ============================================================================
// FA11 — GTK4 GSK Part 3: R8 Atlases, GLYPH_RUN, Twin Slots & TEXTURE_PERSP (6 tests)
// ============================================================================

#[test]
fn t1_fa11_01_feature_negotiation_advertises_part3_and_gates_ops() {
    // 1. Without ForumMenuClient: host_features == 0x1D8 (no FEATURE_APP_MENU).
    let (_mock_no_menu, mut bridge_no_menu) =
        spawn_bridge("t1-fa11-01-nomenu", MockFrescodConfig::default()).unwrap();
    let expected_no_menu = FEATURE_SCENE_V2
        | FEATURE_APPEARANCE
        | FEATURE_POPUPS
        | FEATURE_TEXTURE_PERSP
        | FEATURE_GLYPH_RUN;
    assert_eq!(expected_no_menu, 0x1D8);
    assert_eq!(bridge_no_menu.advertised_host_features(), expected_no_menu);
    let mut init_buf = Vec::new();
    let app_no_menu = bridge_no_menu
        .push_initial_appearance(&mut init_buf)
        .expect("push_initial_appearance without forum menu");
    assert_eq!(app_no_menu.host_features, expected_no_menu);
    let wire_no_menu =
        decode_host_messages(&init_buf).expect("decode TAG_APPEARANCE wire buffer (no menu)");
    assert!(
        matches!(
            wire_no_menu.as_slice(),
            [HostMessage::Appearance(wire_app)] if wire_app.host_features == expected_no_menu
        ),
        "expected single TAG_APPEARANCE wire record with host_features == 0x1D8, got {wire_no_menu:?}"
    );

    // 2. With live ForumMenuClient: host_features == 0x1F8 (ALL_V2_PART3_FEATURES).
    let status = MockForumStatusServer::spawn(MockForumStatusMode::Normal).unwrap();
    let client = ForumMenuClient::try_connect_path(status.path()).expect("connect forum status");
    let (mock, mut bridge) =
        spawn_bridge_with_forum_menu("t1-fa11-01-menu", MockFrescodConfig::default(), client)
            .unwrap();
    assert_eq!(ALL_V2_PART3_FEATURES, 0x1F8);
    assert_eq!(bridge.advertised_host_features(), ALL_V2_PART3_FEATURES);
    init_buf.clear();
    let app_with_menu = bridge
        .push_initial_appearance(&mut init_buf)
        .expect("push_initial_appearance with forum menu");
    assert_eq!(app_with_menu.host_features, ALL_V2_PART3_FEATURES);
    let wire_with_menu =
        decode_host_messages(&init_buf).expect("decode TAG_APPEARANCE wire buffer (with menu)");
    assert!(
        matches!(
            wire_with_menu.as_slice(),
            [HostMessage::Appearance(wire_app)] if wire_app.host_features == ALL_V2_PART3_FEATURES
        ),
        "expected single TAG_APPEARANCE wire record with host_features == 0x1F8, got {wire_with_menu:?}"
    );

    // 3. Fail-closed gating: R8 SlotSetBlob without FEATURE_GLYPH_RUN.
    let (r8_blob, r8_set_op) = make_r8_atlas_blob(10, 32, 32, 0xA5);
    let mut out = Vec::new();
    mock.clear_ops();
    let err = send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        320,
        240,
        FEATURE_SCENE_V2 | FEATURE_TEXTURE_PERSP,
        &[r8_blob.clone()],
        &[r8_set_op.clone()],
        &mut out,
    )
    .unwrap_err();
    assert!(
        matches!(err, BridgeError::Invalid(_)),
        "R8 SlotSetBlob without FEATURE_GLYPH_RUN must fail with BridgeError::Invalid, got {err:?}"
    );
    assert!(!bridge.has_active_frame());
    assert!(out.is_empty());
    assert_eq!(bridge.texture_used_bytes(), 0);
    assert!(!mock.snapshot_ops().iter().any(|o| matches!(
        o.decoded,
        DecodedFrescoOp::WindowPresent(_) | DecodedFrescoOp::WindowPresentDamage(_)
    )));

    // Bind valid R8 slot (10) and RGBA8 slot (20) with full Part 3 features so we can test op gating.
    let (rgba_blob, rgba_set_op) = make_solid_slot_blob(20, 32, 32, [0x40, 0x80, 0xC0, 0xFF]);
    send_frame_step(
        &mut bridge,
        1,
        1,
        2,
        320,
        240,
        ALL_V2_PART3_FEATURES,
        &[r8_blob, rgba_blob],
        &[r8_set_op, rgba_set_op],
        &mut out,
    )
    .expect("setup frame with ALL_V2_PART3_FEATURES must succeed");
    let setup_ops = mock.wait_until(Duration::from_secs(1), |ops| {
        ops.iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::WindowPresent(_)))
    });
    assert!(
        setup_ops
            .iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::SceneFrameEnd)),
        "setup frame must emit SceneFrameEnd"
    );
    assert!(
        setup_ops
            .iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::WindowPresent(_))),
        "setup frame must emit WindowPresent"
    );

    // 4. R8 SlotUpdateRegion without FEATURE_GLYPH_RUN must fail closed.
    out.clear();
    mock.clear_ops();
    let err = send_frame_step(
        &mut bridge,
        1,
        1,
        3,
        320,
        240,
        FEATURE_SCENE_V2 | FEATURE_TEXTURE_PERSP,
        &[],
        &[make_r8_slot_update_region(10, 0, 0, 4, 4, vec![0xFF; 16])],
        &mut out,
    )
    .unwrap_err();
    assert!(matches!(err, BridgeError::Invalid(_)));
    assert!(!bridge.has_active_frame());
    assert!(out.is_empty());
    assert!(!mock.snapshot_ops().iter().any(|o| matches!(
        o.decoded,
        DecodedFrescoOp::WindowPresent(_) | DecodedFrescoOp::WindowPresentDamage(_)
    )));

    // 5. NodeSetGlyphRun without FEATURE_GLYPH_RUN must fail closed.
    out.clear();
    mock.clear_ops();
    let glyph = make_mono_glyph(0.0, 0.0, 0, 0, 8, 12, 0.0, 10.0);
    let err = send_frame_step(
        &mut bridge,
        1,
        1,
        4,
        320,
        240,
        FEATURE_SCENE_V2 | FEATURE_TEXTURE_PERSP,
        &[],
        &[make_glyph_run_op(
            100,
            10.0,
            20.0,
            10,
            32,
            32,
            token("text_primary").light_srgb,
            vec![glyph],
        )],
        &mut out,
    )
    .unwrap_err();
    assert!(matches!(err, BridgeError::Invalid(_)));
    assert!(!bridge.has_active_frame());
    assert!(out.is_empty());
    assert!(!mock.snapshot_ops().iter().any(|o| matches!(
        o.decoded,
        DecodedFrescoOp::WindowPresent(_) | DecodedFrescoOp::WindowPresentDamage(_)
    )));

    // 6. NodeSetTexturePersp without FEATURE_TEXTURE_PERSP must fail closed.
    out.clear();
    mock.clear_ops();
    let err = send_frame_step(
        &mut bridge,
        1,
        1,
        5,
        320,
        240,
        FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN,
        &[],
        &[make_texture_persp_op(
            101,
            20,
            persp_rect_homography(10.0, 10.0, 64.0, 64.0),
            [0.0, 0.0, 1.0, 1.0],
            1.0,
            None,
        )],
        &mut out,
    )
    .unwrap_err();
    assert!(matches!(err, BridgeError::Invalid(_)));
    assert!(!bridge.has_active_frame());
    assert!(out.is_empty());
    assert!(!mock.snapshot_ops().iter().any(|o| matches!(
        o.decoded,
        DecodedFrescoOp::WindowPresent(_) | DecodedFrescoOp::WindowPresentDamage(_)
    )));
}

#[test]
fn t1_fa11_02_r8_slot_set_blob_update_region_odd_dims_and_1bpp_budget() {
    assert_eq!(PixelFormat::from_u8(5), Some(PixelFormat::R8));
    assert_eq!(PixelFormat::from_u8(6), None);
    assert_eq!(PixelFormat::R8.bytes_per_pixel(), 1);

    let (mock, mut bridge) = spawn_bridge("t1-fa11-02", MockFrescodConfig::default()).unwrap();
    let mut out = Vec::new();

    // Odd 17 x 13 R8 atlas (221 bytes, 1 B/px).
    let pixels: Vec<u8> = (0u32..(17 * 13)).map(|i| ((i * 37 + 11) & 0xFF) as u8).collect();
    let (blob, set_op) = make_r8_atlas_blob_bytes(42, 17, 13, pixels);
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        200,
        200,
        FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN,
        &[blob],
        &[set_op],
        &mut out,
    )
    .expect("odd-dim R8 SlotSetBlob must succeed");

    let ops = mock.wait_until(Duration::from_secs(1), |ops| {
        ops.iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::WindowPresent(_)))
    });
    let fwin = bridge.fresco_window_id(1).expect("window 1 created");
    let r8_sets = find_slot_sets(&ops, Some(TextureFormat::R8Unorm));
    assert_eq!(r8_sets.len(), 1, "expected 1 R8Unorm SlotSet");
    let (slot_win, slot_set) = &r8_sets[0];
    assert_eq!(*slot_win, fwin);
    let r8_fslot = slot_set.slot_id;
    assert!(matches!(
        slot_set.kind,
        SlotKind::Texture(desc) if desc.width == 17 && desc.height == 13 && desc.format == TextureFormat::R8Unorm
    ));
    // R8 slots must NOT auto-install an ATRIUM_CORE_TEXTURE node.
    assert!(
        !ops.iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::SceneNodeTexture { .. })),
        "R8 atlas slot must not auto-install a SceneNodeTexture node"
    );
    assert_eq!(
        bridge.texture_used_bytes(),
        221,
        "R8 atlas must be accounted at exact 1 B/px (17 * 13 = 221), not 4 B/px"
    );
    let tracked = mock
        .bound_slot(fwin, r8_fslot)
        .expect("MockFrescod must track bound R8 slot");
    assert_eq!(tracked.blob_len, Some(221));
    assert_eq!(tracked.update_count, 0);

    // Frame 2: odd offset & odd dimensions (x=3, y=5, w=7, h=7 -> 49 bytes, 3+7<=17, 5+7<=13).
    mock.clear_ops();
    out.clear();
    let patch: Vec<u8> = (0u8..49).map(|b| b.wrapping_mul(5).wrapping_add(1)).collect();
    send_frame_step(
        &mut bridge,
        1,
        1,
        2,
        200,
        200,
        FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN,
        &[],
        &[make_r8_slot_update_region(42, 3, 5, 7, 7, patch.clone())],
        &mut out,
    )
    .expect("odd-rect R8 SlotUpdateRegion must succeed");

    let ops2 = mock.wait_until(Duration::from_secs(1), |ops| {
        ops.iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::WindowPresent(_)))
    });
    let updates = find_slot_updates(&ops2, Some(r8_fslot));
    assert_eq!(updates.len(), 1);
    let (upd_win, upd) = &updates[0];
    assert_eq!(*upd_win, fwin);
    assert_eq!(upd.dst_x, 3);
    assert_eq!(upd.dst_y, 5);
    assert_eq!(upd.width, 7);
    assert_eq!(upd.height, 7);
    assert_eq!(upd.bytes, patch);
    assert_eq!(bridge.texture_used_bytes(), 221);
    let tracked_after = mock
        .bound_slot(fwin, r8_fslot)
        .expect("bound slot persists across clear_ops");
    assert_eq!(tracked_after.update_count, 1);

    // Frame 3: SlotClear reclaims exact 221 bytes and removes tracked slot.
    mock.clear_ops();
    out.clear();
    send_frame_step(
        &mut bridge,
        1,
        1,
        3,
        200,
        200,
        FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN,
        &[],
        &[SceneOp::SlotClear { slot_id: 42 }],
        &mut out,
    )
    .expect("SlotClear on R8 atlas must succeed");
    let ops3 = mock.wait_until(Duration::from_secs(1), |ops| {
        ops.iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::SlotClear(_)))
    });
    assert!(
        ops3.iter().any(|o| matches!(
            o.decoded,
            DecodedFrescoOp::SlotClear(ref c)
                if o.target_window_id == fwin && c.slot_id == r8_fslot
        )),
        "expected OP_SLOT_CLEAR for R8 slot {r8_fslot} on window {fwin}, got {ops3:?}"
    );
    assert_eq!(bridge.texture_used_bytes(), 0);
    assert!(mock.bound_slot(fwin, r8_fslot).is_none());
}

#[test]
fn t1_fa11_03_glyph_run_monochrome_wire_and_srgb_linearization() {
    // 1. Wire round-trip: 0 glyphs (34 B exact) and 3 glyphs (34 + 3*32 = 130 B exact).
    let empty_run = make_glyph_run_op(7, 12.5, 24.0, 9, 256, 128, [0x11, 0x22, 0x33, 0xFF], vec![]);
    let empty_rec = empty_run.to_op_record().expect("encode empty glyph run");
    assert_eq!(empty_rec.op, op::NODE_SET_GLYPH_RUN);
    assert_eq!(empty_rec.op, 0x001B);
    assert_eq!(2 + empty_rec.payload.len(), GLYPH_RUN_HEADER_LEN);
    assert_eq!(empty_rec.decode_scene_op().unwrap(), empty_run);

    let tint_srgb = [0x9E, 0x66, 0x28, 0xCC]; // Midtone Atrium bronze #9E6628 @ 80% alpha.
    let glyphs = vec![
        make_mono_glyph(0.0, 0.0, 0, 0, 10, 14, 1.0, 12.0),
        make_mono_glyph(11.5, 0.0, 12, 0, 9, 14, 0.5, 12.0),
        make_mono_glyph(22.0, 0.5, 24, 16, 12, 16, 0.0, 13.0),
    ];
    let run_op = make_glyph_run_op(77, 48.0, 96.0, 11, 256, 128, tint_srgb, glyphs.clone());
    let run_rec = run_op.to_op_record().expect("encode 3-glyph run");
    assert_eq!(2 + run_rec.payload.len(), GLYPH_RUN_HEADER_LEN + 3 * 32);
    assert_eq!(run_rec.decode_scene_op().unwrap(), run_op);

    // 2. End-to-end bridge translation + IEC 61966-2-1 linearization check.
    let (mock, mut bridge) = spawn_bridge("t1-fa11-03", MockFrescodConfig::default()).unwrap();
    let (blob, set_op) = make_r8_atlas_blob(11, 256, 128, 0xE0);
    let mut out = Vec::new();
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        640,
        480,
        FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN,
        &[blob],
        &[set_op, run_op],
        &mut out,
    )
    .expect("monochrome glyph run frame must succeed");

    let ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    let r8_sets = find_slot_sets(&ops, Some(TextureFormat::R8Unorm));
    assert_eq!(r8_sets.len(), 1);
    let r8_fslot = r8_sets[0].1.slot_id;

    let runs = find_glyph_runs(&ops);
    assert_eq!(runs.len(), 1);
    let (_, _, params) = &runs[0];
    assert_eq!(params.atlas_slot_id, r8_fslot);
    assert_eq!(params.atlas_width, 256);
    assert_eq!(params.atlas_height, 128);
    assert!((params.x - 48.0).abs() < 1e-6);
    assert!((params.y - 96.0).abs() < 1e-6);

    let expected_linear = srgb8_to_linear_rgba(tint_srgb);
    let got_rgba = [params.r, params.g, params.b, params.a];
    assert!(
        approx_rgba(got_rgba, expected_linear, 1e-4),
        "expected IEC-linearized {expected_linear:?}, got {got_rgba:?}"
    );
    // Explicitly verify it is NOT raw unlinearized sRGB (0x9E/255 ≈ 0.6196 vs linear ≈ 0.3419).
    let unlinearized_r = f32::from(tint_srgb[0]) / 255.0;
    assert!(
        (params.r - unlinearized_r).abs() > 0.2,
        "red channel must be IEC-linearized, not raw sRGB"
    );

    assert_eq!(params.glyphs.len(), 3);
    for (g_got, g_exp) in params.glyphs.iter().zip(glyphs.iter()) {
        assert!((g_got.dx - g_exp.dx).abs() < 1e-6);
        assert!((g_got.dy - g_exp.dy).abs() < 1e-6);
        assert_eq!(g_got.atlas_u, g_exp.atlas_u);
        assert_eq!(g_got.atlas_v, g_exp.atlas_v);
        assert_eq!(g_got.atlas_w, g_exp.atlas_w);
        assert_eq!(g_got.atlas_h, g_exp.atlas_h);
        assert!((g_got.bearing_x - g_exp.bearing_x).abs() < 1e-6);
        assert!((g_got.bearing_y - g_exp.bearing_y).abs() < 1e-6);
    }
    assert_zero_forbidden_win_blue(&ops);
}

#[test]
fn t1_fa11_04_glyph_run_color_emoji_twin_slot_both_bind_orders() {
    let (mock, mut bridge) = spawn_bridge("t1-fa11-04", MockFrescodConfig::default()).unwrap();
    let mut out = Vec::new();

    // Window 1: R8-first (guest slot 500 R8, then 500 ^ 0x0800_0000 RGBA8).
    let (r8_blob_1, r8_op_1) = make_r8_atlas_blob(500, 256, 256, 0xFF);
    let (color_slot_1, color_blob_1, color_op_1) =
        make_paired_color_atlas_blob(500, 256, 256, [0xE6, 0xB4, 0x22, 0xFF]);
    assert_eq!(color_slot_1, 500 ^ COLOR_ATLAS_SLOT_XOR);
    let mixed_glyphs = vec![
        make_mono_glyph(0.0, 0.0, 4, 8, 12, 16, 1.0, 14.0),
        make_color_emoji_glyph(16.0, 0.0, 16, 8, 24, 24, 0.0, 20.0),
    ];
    let run_op_1 = make_glyph_run_op(
        10,
        24.0,
        40.0,
        500,
        256,
        256,
        token("text_primary").light_srgb,
        mixed_glyphs,
    );
    let emoji_patch = vec![0xFF; 8 * 8 * 4];
    let upd_color_1 = make_rgba8_slot_update_region(color_slot_1, 16, 8, 8, 8, emoji_patch.clone());

    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        640,
        480,
        FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN,
        &[r8_blob_1, color_blob_1],
        &[r8_op_1, color_op_1, upd_color_1, run_op_1],
        &mut out,
    )
    .expect("Window 1 R8-first twin slot frame must succeed");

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
    let r8_1 = find_slot_sets(&ops1, Some(TextureFormat::R8Unorm));
    let rgba_1 = find_slot_sets(&ops1, Some(TextureFormat::Rgba8UnormSrgb));
    assert_eq!(r8_1.len(), 1);
    assert_eq!(rgba_1.len(), 1);
    let r8_fslot_1 = r8_1[0].1.slot_id;
    let rgba_fslot_1 = rgba_1[0].1.slot_id;
    assert_ne!(r8_fslot_1, rgba_fslot_1);
    assert!(r8_fslot_1 < COLOR_ATLAS_SLOT_XOR);
    assert!(rgba_fslot_1 >= COLOR_ATLAS_SLOT_XOR);
    assert_eq!(
        color_atlas_slot(r8_fslot_1),
        rgba_fslot_1,
        "R8-first twin pairing must satisfy color_atlas_slot(r8) == rgba"
    );

    let tracked_r8_1 = mock.bound_slot(fwin1, r8_fslot_1).unwrap();
    assert_eq!(tracked_r8_1.blob_len, Some(256 * 256));
    let tracked_rgba_1 = mock.bound_slot(fwin1, rgba_fslot_1).unwrap();
    assert_eq!(tracked_rgba_1.blob_len, Some(128 * 128 * 4));
    assert_eq!(tracked_rgba_1.update_count, 1);

    let color_updates = find_slot_updates(&ops1, Some(rgba_fslot_1));
    assert_eq!(color_updates.len(), 1);
    assert_eq!(color_updates[0].1.dst_x, 16);
    assert_eq!(color_updates[0].1.dst_y, 8);
    assert_eq!(color_updates[0].1.bytes, emoji_patch);

    let runs1 = find_glyph_runs(&ops1);
    assert_eq!(runs1.len(), 1);
    assert_eq!(runs1[0].2.atlas_slot_id, r8_fslot_1);
    assert_eq!(runs1[0].2.glyphs.len(), 2);
    assert_eq!(runs1[0].2.glyphs[0].atlas_u & GLYPH_COLOR, 0);
    assert_eq!(runs1[0].2.glyphs[1].atlas_u, 16 | GLYPH_COLOR);

    // Window 2: RGBA8-first (guest slot 600 ^ 0x0800_0000 RGBA8, then 600 R8).
    mock.clear_ops();
    out.clear();
    let (color_slot_2, color_blob_2, color_op_2) =
        make_paired_color_atlas_blob(600, 256, 256, [0x22, 0x99, 0xDD, 0xFF]);
    let (r8_blob_2, r8_op_2) = make_r8_atlas_blob(600, 256, 256, 0xC0);
    let run_op_2 = make_glyph_run_op(
        11,
        10.0,
        20.0,
        600,
        256,
        256,
        token("text_primary").dark_srgb,
        vec![make_color_emoji_glyph(0.0, 0.0, 0, 0, 32, 32, 0.0, 28.0)],
    );
    send_frame_step(
        &mut bridge,
        2,
        1,
        1,
        640,
        480,
        FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN,
        &[color_blob_2, r8_blob_2],
        &[color_op_2, r8_op_2, run_op_2],
        &mut out,
    )
    .expect("Window 2 RGBA8-first twin slot frame must succeed");

    let ops2 = mock.wait_for_frame_end(1, Duration::from_secs(1));
    let r8_2 = find_slot_sets(&ops2, Some(TextureFormat::R8Unorm));
    let rgba_2 = find_slot_sets(&ops2, Some(TextureFormat::Rgba8UnormSrgb));
    assert_eq!(r8_2.len(), 1);
    assert_eq!(rgba_2.len(), 1);
    let r8_fslot_2 = r8_2[0].1.slot_id;
    let rgba_fslot_2 = rgba_2[0].1.slot_id;
    assert_ne!(r8_fslot_2, rgba_fslot_2);
    assert_eq!(
        color_atlas_slot(r8_fslot_2),
        rgba_fslot_2,
        "RGBA8-first twin pairing must satisfy color_atlas_slot(r8) == rgba"
    );
    let runs2 = find_glyph_runs(&ops2);
    assert_eq!(runs2.len(), 1);
    assert_eq!(runs2[0].2.atlas_slot_id, r8_fslot_2);
    assert_eq!(runs2[0].2.glyphs[0].atlas_u, GLYPH_COLOR);
    let _ = color_slot_2;
}

#[test]
fn t1_fa11_05_texture_persp_pure_affine_and_3d_keystone_with_uv_opacity_clip() {
    let affine_h = persp_rect_homography(40.0, 30.0, 200.0, 120.0);
    let affine_op = make_texture_persp_op(10, 1, affine_h, [0.0, 0.0, 1.0, 1.0], 1.0, None);
    let affine_rec = affine_op.to_op_record().expect("encode affine persp");
    assert_eq!(affine_rec.op, op::NODE_SET_TEXTURE_PERSP);
    assert_eq!(affine_rec.op, 0x001C);
    assert_eq!(2 + affine_rec.payload.len(), NODE_SET_TEXTURE_PERSP_LEN);
    assert_eq!(affine_rec.decode_scene_op().unwrap(), affine_op);

    let keystone_h = persp_rotate_y(512.0, 320.0, 320.0, 200.0, 600.0, 35.0);
    let keystone_uv = [0.125, 0.25, 0.875, 0.75];
    let keystone_clip = Some([340.0, 190.0, 640.0, 450.0]);
    let keystone_op = make_texture_persp_op(11, 1, keystone_h, keystone_uv, 0.85, keystone_clip);
    let keystone_rec = keystone_op.to_op_record().expect("encode keystone persp");
    assert_eq!(2 + keystone_rec.payload.len(), NODE_SET_TEXTURE_PERSP_LEN);
    assert_eq!(keystone_rec.decode_scene_op().unwrap(), keystone_op);

    let (mock, mut bridge) = spawn_bridge("t1-fa11-05", MockFrescodConfig::default()).unwrap();
    let (blob, set_op) = make_solid_slot_blob(1, 128, 128, [0x60, 0x70, 0x80, 0xFF]);
    let mut out = Vec::new();
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        1024,
        640,
        FEATURE_SCENE_V2 | FEATURE_TEXTURE_PERSP,
        &[blob],
        &[set_op, affine_op, keystone_op],
        &mut out,
    )
    .expect("texture_persp frame must succeed");

    let ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    let rgba_sets = find_slot_sets(&ops, Some(TextureFormat::Rgba8UnormSrgb));
    assert_eq!(rgba_sets.len(), 1);
    let fslot = rgba_sets[0].1.slot_id;

    let persps = find_texture_persps(&ops);
    assert_eq!(persps.len(), 2);

    let p0 = persps[0].2;
    assert_eq!(p0.slot_id, fslot);
    assert_eq!(p0.homography, affine_h);
    assert_eq!(p0.uv_rect, [0.0, 0.0, 1.0, 1.0]);
    assert!((p0.opacity - 1.0).abs() < 1e-6);
    assert_eq!(p0.clip, None);
    assert!(p0.validate().is_ok());

    let p1 = persps[1].2;
    assert_eq!(p1.slot_id, fslot);
    assert_eq!(p1.homography, keystone_h);
    assert_eq!(p1.uv_rect, keystone_uv);
    assert!((p1.opacity - 0.85).abs() < 1e-6);
    assert_eq!(p1.clip, keystone_clip);
    assert!(p1.validate().is_ok());
    // Confirm genuine projective foreshortening (non-zero h[6]).
    assert!(p1.homography[6].abs() > 0.25);
}

#[test]
fn t1_fa11_06_texture_persp_multiband_uv_remap_and_straddle_rejection() {
    let (mock, mut bridge) = spawn_bridge("t1-fa11-06", MockFrescodConfig::default()).unwrap();
    let width = 2048u32;
    let height = 2100u32;
    let stride = width * 4;
    let total_bytes = (stride as usize) * (height as usize);
    let mem = SliceGuestMemory {
        bytes: vec![0x77u8; total_bytes],
    };
    let desc = ShmSurfaceDesc {
        slot_id: 7,
        width,
        height,
        stride,
        format: PixelFormat::Rgba8,
        dmg_x: 0,
        dmg_y: 0,
        dmg_w: width,
        dmg_h: height,
        segments: vec![GuestSgSeg {
            gpa: 0,
            len: total_bytes as u32,
        }],
    };

    // Frame 1: bind 2048x2100 RGBA8 surface (2 bands: rows 0..2047 and rows 2047..2100)
    // and emit one Band-0 persp node and one Band-1 persp node.
    let mut out = Vec::new();
    let now = Instant::now();
    bridge
        .handle_guest_message(
            GuestMessage::Begin(FrameBegin {
                window: 1,
                epoch: 1,
                base: 0,
                version: 1,
                width: 1024,
                height: 640,
                features: FEATURE_SCENE_V2 | FEATURE_TEXTURE_PERSP,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    bridge
        .handle_guest_message(GuestMessage::ShmSurface(desc), &mem, Some(&mut out), now)
        .expect("2048x2100 ShmSurface must bind into 2 bands");

    let band0_uv = [0.0, 0.0, 1.0, 1024.0 / 2100.0];
    let band1_uv = [0.1, 2050.0 / 2100.0, 0.9, 2090.0 / 2100.0];
    let op_b0 = make_texture_persp_op(
        20,
        7,
        persp_rect_homography(10.0, 10.0, 400.0, 200.0),
        band0_uv,
        1.0,
        None,
    );
    let op_b1 = make_texture_persp_op(
        21,
        7,
        persp_rotate_y(600.0, 320.0, 300.0, 160.0, 600.0, 25.0),
        band1_uv,
        0.9,
        None,
    );
    bridge
        .handle_guest_message(
            GuestMessage::Op(op_b0.to_op_record().unwrap()),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Band-0 NodeSetTexturePersp must succeed");
    bridge
        .handle_guest_message(
            GuestMessage::Op(op_b1.to_op_record().unwrap()),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Band-1 NodeSetTexturePersp must succeed");
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .unwrap();

    let ops = mock.wait_until(Duration::from_secs(1), |ops| {
        ops.iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::WindowPresent(_)))
    });
    assert!(
        ops.iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::WindowPresent(_))),
        "Frame 1 must emit WindowPresent"
    );
    let band_sets = find_slot_sets(&ops, Some(TextureFormat::Rgba8UnormSrgb));
    assert_eq!(band_sets.len(), 2, "2048x2100 RGBA8 surface must produce 2 bands");
    let fslot_0 = band_sets[0].1.slot_id;
    let fslot_1 = band_sets[1].1.slot_id;
    assert_ne!(fslot_0, fslot_1);

    let persps = find_texture_persps(&ops);
    assert_eq!(persps.len(), 2);
    assert_eq!(persps[0].2.slot_id, fslot_0);
    assert!((persps[0].2.uv_rect[1] - 0.0).abs() < 1e-4);
    assert!((persps[0].2.uv_rect[3] - (1024.0 / 2047.0)).abs() < 2e-3);

    assert_eq!(persps[1].2.slot_id, fslot_1);
    assert!((persps[1].2.uv_rect[0] - 0.1).abs() < 1e-6);
    assert!((persps[1].2.uv_rect[2] - 0.9).abs() < 1e-6);
    assert!((persps[1].2.uv_rect[1] - (3.0 / 53.0)).abs() < 2e-3);
    assert!((persps[1].2.uv_rect[3] - (43.0 / 53.0)).abs() < 2e-3);

    // Frame 2: UV straddling Band 0 and Band 1 must be rejected.
    out.clear();
    mock.clear_ops();
    let straddle = make_texture_persp_op(
        22,
        7,
        persp_rect_homography(0.0, 0.0, 200.0, 200.0),
        [0.0, 0.5, 1.0, 0.99],
        1.0,
        None,
    );
    let err = send_frame_step(
        &mut bridge,
        1,
        1,
        2,
        1024,
        640,
        FEATURE_SCENE_V2 | FEATURE_TEXTURE_PERSP,
        &[],
        &[straddle],
        &mut out,
    )
    .unwrap_err();
    assert!(
        matches!(
            err,
            BridgeError::Invalid("NodeSetTextureXf UV rect spans multiple tiled surface bands")
        ),
        "expected band straddle rejection, got {err:?}"
    );
    assert!(!bridge.has_active_frame());
    assert!(out.is_empty());
    let leak_ops = mock.snapshot_ops();
    assert!(
        !leak_ops.iter().any(|o| matches!(
            o.decoded,
            DecodedFrescoOp::WindowPresent(_)
                | DecodedFrescoOp::WindowPresentDamage(_)
                | DecodedFrescoOp::SceneNodeTexturePersp { .. }
        )),
        "band-straddling NodeSetTexturePersp must not leak presentation or texture_persp ops to MockFrescod, got {leak_ops:?}"
    );
}
