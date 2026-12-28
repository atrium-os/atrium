//! Tier 2 — Boundary & Corner Cases (51 opaque-box tests: 5 per Feature Area FA1–FA9 + 6 FA11).
//!
//! Includes trailing 1-byte smuggling across all 19 v2 record/op types (`t2_fa9_02`),
//! Part 3 trailing-byte smuggling & 2,000-case mutation fuzzing (`t2_fa11_06`),
//! and deterministic >= 5,000-case wire byte-mutation fuzzing (`t2_fa9_05`).

#![forbid(unsafe_code)]

use std::io::Cursor;
use std::time::{Duration, Instant};

use fresco_protocol::{
    focus_cause as fresco_focus_cause, popup_align, popup_side, AppearancePayload,
    FillPaint as FrescoFillPaint, SlotKind, TextureFormat, TexturePerspParams,
    WindowFocusChangedEvent, APPEARANCE_DARK, APPEARANCE_LIGHT,
};
use peregrinus_bridge::{
    convert_to_rgba8, BridgeError, ForumMenuClient, SliceGuestMemory, MAX_BAND_BYTES,
    MAX_V2_FONTS_PER_CONN, MAX_V2_GROUPS_PER_WINDOW, MAX_V2_GROUP_DEPTH, MAX_V2_NODES_PER_WINDOW,
    MAX_V2_POPUPS_PER_CONN,
};
use peregrinus_e2e_scenegraph::guest::{
    base_manifest_toml, count_accent_fill_ctas, decode_host_messages, make_color_emoji_glyph,
    make_glyph_run_op, make_mono_glyph, make_r8_atlas_blob, make_r8_atlas_blob_bytes,
    make_r8_slot_update_region, make_rgba8_slot_update_region, make_solid_slot_blob,
    make_texture_persp_op, parse_manifest_appearance, persp_rect_homography, persp_rotate_y,
    send_frame_step, spawn_bridge, spawn_bridge_with_forum_menu, StreamBridgeSession,
};
use peregrinus_e2e_scenegraph::mock_forum_status::{MockForumStatusMode, MockForumStatusServer};
use peregrinus_e2e_scenegraph::mock_frescod::{
    find_glyph_runs, find_slot_sets, find_slot_updates, DecodedFrescoOp, MockFrescodConfig,
};
use peregrinus_e2e_scenegraph::tokens::{
    approx_rgba, font_alias, metrics, radius, srgb8_to_linear_rgba, srgb8_to_srgb_f32,
    srgb_to_linear, token,
};
use peregrinus_manifest::{ManifestError, PeregrinusManifest, MAX_MANIFEST_BYTES};
use peregrinus_wire::{
    appearance_scheme, fill_rule, fill_verb, focus_cause, group_flags, op, tag, Ack, AppMenuItem,
    AppMenuMessage, AppMenuPicked, AppMenuSection, Appearance, FillPaint, FontOpen, FontReply,
    FrameBegin, GradientStop, GuestMessage, GuestSgSeg, HostMessage, InputEvent, PadState,
    PixelFormat, PopupEvent, PopupOpen, PopupPlace, Record, RecordDecoder, SceneOp, ShmSurfaceDesc, TextMeasure, TextMeasureReply, WireError, FEATURE_APP_MENU, FEATURE_GLYPH_RUN,
    FEATURE_SCENE_V2, FEATURE_TEXTURE_PERSP, GLYPH_INSTANCE_LEN, GLYPH_RUN_HEADER_LEN,
    MAX_APP_MENU_ITEMS, MAX_APP_MENU_LABEL_BYTES, MAX_APP_MENU_NAME_BYTES, MAX_APP_MENU_SECTIONS,
    MAX_APP_MENU_TITLE_BYTES, MAX_FILL_STOPS, MAX_FONT_NAME_BYTES, MAX_GLYPH_RUN_GLYPHS,
    MAX_GROUP_SCALE, MAX_LINEAR_TRANSFORM, MAX_PADS, MAX_RECORD_BYTES, MAX_SCENE_COORD,
    MAX_SURFACE_DIM, MAX_TEXTURE_PERSP_HOMOG_XY, MAX_TEXTURE_PERSP_PROJ, MAX_TEXT_RUN_BYTES,
    MAX_TEXT_SIZE_MILLI, MAX_TEXT_SIZE_PX, MIN_GROUP_SCALE, MIN_TEXTURE_PERSP_DET,
    MIN_TEXTURE_PERSP_W, MIN_TEXT_SIZE_MILLI, MIN_TEXT_SIZE_PX, NODE_SET_TEXTURE_PERSP_LEN,
};

// ============================================================================
// FA1 Boundaries (5 tests)
// ============================================================================

#[test]
fn t2_fa1_01_rect_rounded_exact_coord_size_radius_boundaries() {
    let ok_cases = [
        SceneOp::NodeSetRectRounded {
            node_id: 1,
            z: i32::MIN,
            x: -MAX_SCENE_COORD,
            y: MAX_SCENE_COORD,
            w: MAX_SCENE_COORD,
            h: 0.001,
            radius: 0.0,
            rgba: [0, 0, 0, 0],
        },
        SceneOp::NodeSetRectRounded {
            node_id: u32::MAX,
            z: i32::MAX,
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: MAX_SCENE_COORD,
            radius: MAX_SCENE_COORD,
            rgba: [255, 255, 255, 255],
        },
    ];
    for c in &ok_cases {
        let b = c.encode().expect("boundary valid rect must encode");
        assert_eq!(b.len(), 34);
        assert_eq!(SceneOp::decode(&b).unwrap(), *c);
        // Trailing 1 byte must fail.
        let mut extra = b.clone();
        extra.push(0);
        assert!(SceneOp::decode(&extra).is_err());
    }

    let bad_cases = [
        (0.0, 0.0, 0.0, 10.0, 0.0),              // w == 0
        (0.0, 0.0, 10.0, -1.0, 0.0),             // h < 0
        (MAX_SCENE_COORD + 0.5, 0.0, 10.0, 10.0, 0.0), // x > MAX
        (0.0, 0.0, 10.0, 10.0, -0.001),          // radius < 0
        (f32::NAN, 0.0, 10.0, 10.0, 0.0),        // NaN
        (0.0, f32::INFINITY, 10.0, 10.0, 0.0),   // +Inf
    ];
    for (x, y, w, h, r) in bad_cases {
        let bad = SceneOp::NodeSetRectRounded {
            node_id: 1,
            z: 0,
            x,
            y,
            w,
            h,
            radius: r,
            rgba: [0; 4],
        };
        assert!(bad.validate().is_err(), "expected invalid rect ({x},{y},{w},{h},{r})");
    }
}

#[test]
fn t2_fa1_02_group_transform_clip_half_open_and_flags_boundaries() {
    let ok_min = SceneOp::NodeSetGroup {
        node_id: 1,
        parent: None,
        order: 0,
        transform: [MIN_GROUP_SCALE, 0.0, 0.0, MIN_GROUP_SCALE, -MAX_SCENE_COORD, MAX_SCENE_COORD],
        clip: Some([10.0, 20.0, 10.0, 20.0]), // empty half-open x0==x1, y0==y1
        opacity: 0.0,
        flags: group_flags::KNOWN,
    };
    let b = ok_min.encode().unwrap();
    assert_eq!(b.len(), 64);
    assert_eq!(SceneOp::decode(&b).unwrap(), ok_min);

    let ok_max = SceneOp::NodeSetGroup {
        node_id: 2,
        parent: Some(1),
        order: u32::MAX,
        transform: [MAX_GROUP_SCALE, 0.0, 0.0, MAX_GROUP_SCALE, 0.0, 0.0],
        clip: None,
        opacity: 1.0,
        flags: 0,
    };
    assert_eq!(SceneOp::decode(&ok_max.encode().unwrap()).unwrap(), ok_max);

    // Non-uniform, shear, out-of-range scale, unknown flags, inverted clip, bad opacity.
    let mk_group = |transform: [f32; 6], clip: Option<[f32; 4]>, opacity: f32, flags: u32| {
        SceneOp::NodeSetGroup {
            node_id: 2,
            parent: Some(1),
            order: u32::MAX,
            transform,
            clip,
            opacity,
            flags,
        }
    };
    let id_t = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    let bad_groups = [
        mk_group([1.0, 0.0, 0.0, 2.0, 0.0, 0.0], None, 1.0, 0),
        mk_group([1.0, 0.1, 0.0, 1.0, 0.0, 0.0], None, 1.0, 0),
        mk_group([MIN_GROUP_SCALE * 0.5, 0.0, 0.0, MIN_GROUP_SCALE * 0.5, 0.0, 0.0], None, 1.0, 0),
        mk_group([MAX_GROUP_SCALE + 1.0, 0.0, 0.0, MAX_GROUP_SCALE + 1.0, 0.0, 0.0], None, 1.0, 0),
        mk_group(id_t, None, 1.0, 0x8),
        mk_group(id_t, Some([20.0, 10.0, 10.0, 30.0]), 1.0, 0),
        mk_group(id_t, Some([10.0, 30.0, 20.0, 10.0]), 1.0, 0),
        mk_group(id_t, None, -0.01, 0),
        mk_group(id_t, None, 1.01, 0),
    ];
    for g in &bad_groups {
        assert!(g.validate().is_err(), "expected invalid group {g:?}");
    }

    // Bad has_parent = 2 and has_clip = 2 on raw wire bytes.
    let mut raw_parent = b.clone();
    raw_parent[6] = 2;
    assert!(SceneOp::decode(&raw_parent).is_err());
    let mut raw_clip = b;
    raw_clip[39] = 2;
    assert!(SceneOp::decode(&raw_clip).is_err());
}

#[test]
fn t2_fa1_03_fill_verb_arity_first_move_empty_path_and_stop_boundaries() {
    // Empty path (verb_count=0, point_count=0) is valid Solid min 65 B.
    let empty_solid = SceneOp::NodeSetFill {
        node_id: 1,
        rule: fill_rule::NONZERO,
        transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        opacity: 1.0,
        clip: None,
        paint: FillPaint::Solid { rgba: [0xFF; 4] },
        verbs: vec![],
        points: vec![],
    };
    let eb = empty_solid.encode().unwrap();
    assert_eq!(eb.len(), 65);
    assert_eq!(SceneOp::decode(&eb).unwrap(), empty_solid);

    let mk_fill = |rule: u8, paint: FillPaint, verbs: Vec<u8>, points: Vec<[f32; 2]>| {
        SceneOp::NodeSetFill {
            node_id: 1,
            rule,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            opacity: 1.0,
            clip: None,
            paint,
            verbs,
            points,
        }
    };
    let solid = FillPaint::Solid { rgba: [0xFF; 4] };

    // 16 stops with equal adjacent offsets (0.5, 0.5).
    let mut stops = Vec::with_capacity(MAX_FILL_STOPS);
    for i in 0..MAX_FILL_STOPS {
        let off = if i == 7 || i == 8 {
            0.5
        } else {
            (i as f32) / ((MAX_FILL_STOPS - 1) as f32)
        };
        stops.push(GradientStop {
            offset: off,
            rgba: [0x80, 0x80, 0x80, 0xFF],
        });
    }
    let max_stops = mk_fill(
        fill_rule::NONZERO,
        FillPaint::Linear {
            x0: 0.0,
            y0: 0.0,
            x1: 10.0,
            y1: 0.0,
            stops,
        },
        vec![],
        vec![],
    );
    assert_eq!(SceneOp::decode(&max_stops.encode().unwrap()).unwrap(), max_stops);

    // First verb not MOVE.
    assert!(mk_fill(fill_rule::NONZERO, solid.clone(), vec![fill_verb::LINE], vec![[1.0, 2.0]])
        .validate()
        .is_err());

    // Point count off by +/- 1 (MOVE + QUAD needs 3 points).
    assert!(mk_fill(
        fill_rule::NONZERO,
        solid.clone(),
        vec![fill_verb::MOVE, fill_verb::QUAD],
        vec![[0.0, 0.0], [1.0, 1.0]],
    )
    .validate()
    .is_err());

    // Unknown verb = 5.
    assert!(mk_fill(
        fill_rule::NONZERO,
        solid.clone(),
        vec![fill_verb::MOVE, 5],
        vec![[0.0, 0.0]],
    )
    .validate()
    .is_err());

    // 0 stops, 17 stops, decreasing stops, negative radial radius, rule=2.
    assert!(mk_fill(
        fill_rule::NONZERO,
        FillPaint::Linear {
            x0: 0.0,
            y0: 0.0,
            x1: 1.0,
            y1: 0.0,
            stops: vec![],
        },
        vec![],
        vec![],
    )
    .validate()
    .is_err());

    assert!(mk_fill(
        fill_rule::NONZERO,
        FillPaint::Linear {
            x0: 0.0,
            y0: 0.0,
            x1: 1.0,
            y1: 0.0,
            stops: vec![
                GradientStop {
                    offset: 0.5,
                    rgba: [0; 4]
                };
                MAX_FILL_STOPS + 1
            ],
        },
        vec![],
        vec![],
    )
    .validate()
    .is_err());

    assert!(mk_fill(
        fill_rule::NONZERO,
        FillPaint::Linear {
            x0: 0.0,
            y0: 0.0,
            x1: 1.0,
            y1: 0.0,
            stops: vec![
                GradientStop {
                    offset: 0.6,
                    rgba: [0; 4],
                },
                GradientStop {
                    offset: 0.4,
                    rgba: [0; 4],
                },
            ],
        },
        vec![],
        vec![],
    )
    .validate()
    .is_err());

    assert!(mk_fill(
        fill_rule::NONZERO,
        FillPaint::Radial {
            cx: 0.0,
            cy: 0.0,
            radius: -1.0,
            stops: vec![GradientStop {
                offset: 0.0,
                rgba: [0; 4],
            }],
        },
        vec![],
        vec![],
    )
    .validate()
    .is_err());

    assert!(mk_fill(2, solid, vec![], vec![]).validate().is_err());
}

#[test]
fn t2_fa1_04_bridge_per_window_node_group_depth_caps() {
    // 1. Node cap = MAX_V2_NODES_PER_WINDOW (16_384).
    let (_mock, mut bridge) = spawn_bridge("t2-fa1-04-nodes", MockFrescodConfig::default()).unwrap();
    let mut out = Vec::new();
    let mut ops = Vec::with_capacity(MAX_V2_NODES_PER_WINDOW);
    for id in 1..=(MAX_V2_NODES_PER_WINDOW as u32) {
        ops.push(SceneOp::NodeSetRectRounded {
            node_id: id,
            z: 0,
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
            radius: 0.0,
            rgba: [0xFA, 0xFB, 0xFC, 0xFF],
        });
    }
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        640,
        480,
        FEATURE_SCENE_V2,
        &[],
        &ops,
        &mut out,
    )
    .expect("exact MAX_V2_NODES_PER_WINDOW (16_384) nodes must be accepted");

    // 16_385th distinct node must be rejected.
    let overflow_res = send_frame_step(
        &mut bridge,
        1,
        1,
        2,
        640,
        480,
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
    );
    assert!(overflow_res.is_err(), "16_385th node must be rejected");

    // Clearing 1 node frees 1 slot -> inserting 1 new node succeeds.
    send_frame_step(
        &mut bridge,
        1,
        1,
        3,
        640,
        480,
        FEATURE_SCENE_V2,
        &[],
        &[
            SceneOp::NodeClear { node_id: 1 },
            SceneOp::NodeSetRectRounded {
                node_id: (MAX_V2_NODES_PER_WINDOW as u32) + 1,
                z: 0,
                x: 0.0,
                y: 0.0,
                w: 1.0,
                h: 1.0,
                radius: 0.0,
                rgba: [0xFA, 0xFB, 0xFC, 0xFF],
            },
        ],
        &mut out,
    )
    .expect("clearing 1 node must allow 1 replacement node");

    // 2. Group count cap = MAX_V2_GROUPS_PER_WINDOW (4_096).
    let (_mock2, mut bridge2) = spawn_bridge("t2-fa1-04-groups", MockFrescodConfig::default()).unwrap();
    let mut gops = Vec::with_capacity(MAX_V2_GROUPS_PER_WINDOW);
    for id in 1..=(MAX_V2_GROUPS_PER_WINDOW as u32) {
        gops.push(SceneOp::NodeSetGroup {
            node_id: id,
            parent: None,
            order: id,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            clip: None,
            opacity: 1.0,
            flags: 0,
        });
    }
    send_frame_step(
        &mut bridge2,
        1,
        1,
        1,
        640,
        480,
        FEATURE_SCENE_V2,
        &[],
        &gops,
        &mut out,
    )
    .expect("exact MAX_V2_GROUPS_PER_WINDOW (4_096) groups must be accepted");

    let g_over = send_frame_step(
        &mut bridge2,
        1,
        1,
        2,
        640,
        480,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetGroup {
            node_id: (MAX_V2_GROUPS_PER_WINDOW as u32) + 1,
            parent: None,
            order: 0,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            clip: None,
            opacity: 1.0,
            flags: 0,
        }],
        &mut out,
    );
    assert!(g_over.is_err(), "4_097th group must be rejected");

    // 3. Group depth cap = MAX_V2_GROUP_DEPTH (32) + cycle rejection.
    let (_mock3, mut bridge3) = spawn_bridge("t2-fa1-04-depth", MockFrescodConfig::default()).unwrap();
    let mut depth_ops = Vec::new();
    for d in 1..=(MAX_V2_GROUP_DEPTH as u32) {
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
    send_frame_step(
        &mut bridge3,
        1,
        1,
        1,
        640,
        480,
        FEATURE_SCENE_V2,
        &[],
        &depth_ops,
        &mut out,
    )
    .expect("depth 32 group chain must be accepted");

    let depth_33 = send_frame_step(
        &mut bridge3,
        1,
        1,
        2,
        640,
        480,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetGroup {
            node_id: (MAX_V2_GROUP_DEPTH as u32) + 1,
            parent: Some(MAX_V2_GROUP_DEPTH as u32),
            order: 0,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            clip: None,
            opacity: 1.0,
            flags: 0,
        }],
        &mut out,
    );
    assert!(depth_33.is_err(), "depth 33 group must be rejected");

    // Cycle A -> B -> A must be rejected.
    let cycle = send_frame_step(
        &mut bridge3,
        1,
        1,
        3,
        640,
        480,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetGroup {
            node_id: 1,
            parent: Some(2),
            order: 0,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            clip: None,
            opacity: 1.0,
            flags: 0,
        }],
        &mut out,
    );
    assert!(cycle.is_err(), "group parent cycle must be rejected");
}

#[test]
fn t2_fa1_05_node_place_detach_and_fill_transform_exact_51b_bounds() {
    // NODE_PLACE with has_parent=0 ignores non-zero parent_id bytes on decode.
    let mut raw_place = Vec::new();
    raw_place.extend_from_slice(&op::NODE_PLACE.to_le_bytes());
    raw_place.extend_from_slice(&99u32.to_le_bytes());
    raw_place.push(0u8); // has_parent = 0
    raw_place.extend_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
    raw_place.extend_from_slice(&5u32.to_le_bytes());
    assert_eq!(raw_place.len(), 15);
    assert_eq!(
        SceneOp::decode(&raw_place).unwrap(),
        SceneOp::NodePlace {
            node_id: 99,
            parent: None,
            order: 5
        }
    );

    let mut bad_has_parent = raw_place.clone();
    bad_has_parent[6] = 2;
    assert!(SceneOp::decode(&bad_has_parent).is_err());

    raw_place.push(0);
    assert!(SceneOp::decode(&raw_place).is_err());

    // NODE_SET_FILL_TRANSFORM exact 51 B bounds.
    let ok_xf = SceneOp::NodeSetFillTransform {
        node_id: 1,
        transform: [MAX_LINEAR_TRANSFORM, -MAX_LINEAR_TRANSFORM, 0.0, MAX_LINEAR_TRANSFORM, -MAX_SCENE_COORD, MAX_SCENE_COORD],
        opacity: 0.0,
        clip: Some([0.0, 0.0, 0.0, 0.0]),
    };
    let mut xb = ok_xf.encode().unwrap();
    assert_eq!(xb.len(), 51);
    assert_eq!(SceneOp::decode(&xb).unwrap(), ok_xf);
    xb.push(0);
    assert!(SceneOp::decode(&xb).is_err());

    let bad_xf = SceneOp::NodeSetFillTransform {
        node_id: 1,
        transform: [MAX_LINEAR_TRANSFORM + 0.01, 0.0, 0.0, 1.0, 0.0, 0.0],
        opacity: 0.0,
        clip: None,
    };
    assert!(bad_xf.validate().is_err());
}

// ============================================================================
// FA2 Boundaries (5 tests)
// ============================================================================

#[test]
fn t2_fa2_01_bridge_iec_threshold_boundary_byte10_vs_byte11() {
    let (mock, mut bridge) = spawn_bridge("t2-fa2-01", MockFrescodConfig::default()).unwrap();
    let mut out = Vec::new();
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        200,
        100,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetRectRounded {
            node_id: 1,
            z: 0,
            x: 0.0,
            y: 0.0,
            w: 100.0,
            h: 100.0,
            radius: 0.0,
            rgba: [10, 11, 128, 255],
        }],
        &mut out,
    )
    .expect("rect must translate");

    let ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    let r = ops
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeRect { node_id: 1, params } => Some(params),
            _ => None,
        })
        .expect("missing rect node 1");
    assert!((r.r - srgb_to_linear(10)).abs() < 1e-5, "byte 10 linear branch mismatch: {}", r.r);
    assert!((r.g - srgb_to_linear(11)).abs() < 1e-5, "byte 11 power branch mismatch: {}", r.g);
    assert!(r.g > r.r, "transfer curve must be strictly increasing at threshold");
    assert!((r.b - srgb_to_linear(128)).abs() < 1e-4);
}

#[test]
fn t2_fa2_02_straight_alpha_extremes_without_double_premultiplication() {
    let (mock, mut bridge) = spawn_bridge("t2-fa2-02", MockFrescodConfig::default()).unwrap();
    let mut out = Vec::new();
    let ops_in = vec![
        SceneOp::NodeSetRectRounded {
            node_id: 1,
            z: 0,
            x: 0.0,
            y: 0.0,
            w: 10.0,
            h: 10.0,
            radius: 0.0,
            rgba: [0xFF, 0x80, 0x00, 0x00],
        },
        SceneOp::NodeSetRectRounded {
            node_id: 2,
            z: 1,
            x: 10.0,
            y: 0.0,
            w: 10.0,
            h: 10.0,
            radius: 0.0,
            rgba: [0xFF, 0x80, 0x00, 0x01],
        },
        SceneOp::NodeSetRectRounded {
            node_id: 3,
            z: 2,
            x: 20.0,
            y: 0.0,
            w: 10.0,
            h: 10.0,
            radius: 0.0,
            rgba: [0xFF, 0x80, 0x00, 0xFF],
        },
    ];
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        100,
        100,
        FEATURE_SCENE_V2,
        &[],
        &ops_in,
        &mut out,
    )
    .expect("straight-alpha frame must succeed");

    let ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    for (nid, alpha) in [(1u32, 0u8), (2u32, 1u8), (3u32, 255u8)] {
        let p = ops
            .iter()
            .find_map(|o| match &o.decoded {
                DecodedFrescoOp::SceneNodeRect { node_id, params } if *node_id == nid => Some(params),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing rect node {nid}"));
        let expected = srgb8_to_linear_rgba([0xFF, 0x80, 0x00, alpha]);
        assert!(
            approx_rgba([p.r, p.g, p.b, p.a], expected, 1e-4),
            "node {nid} must preserve straight-alpha RGB (no premultiplication): got {:?} expected {:?}",
            [p.r, p.g, p.b, p.a],
            expected
        );
    }
}

#[test]
fn t2_fa2_03_gradient_stop_16_stops_boundary_midgray_non_linearized() {
    let (mock, mut bridge) = spawn_bridge("t2-fa2-03", MockFrescodConfig::default()).unwrap();
    let mut out = Vec::new();
    let mut stops = Vec::with_capacity(MAX_FILL_STOPS);
    for i in 0..MAX_FILL_STOPS {
        stops.push(GradientStop {
            offset: (i as f32) / ((MAX_FILL_STOPS - 1) as f32),
            rgba: [0x80, 0x80, 0x80, 0x80],
        });
    }
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        200,
        100,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetFill {
            node_id: 1,
            rule: fill_rule::NONZERO,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            opacity: 1.0,
            clip: None,
            paint: FillPaint::Linear {
                x0: 0.0,
                y0: 0.0,
                x1: 200.0,
                y1: 0.0,
                stops,
            },
            verbs: vec![fill_verb::MOVE, fill_verb::LINE, fill_verb::LINE, fill_verb::CLOSE],
            points: vec![[0.0, 0.0], [200.0, 0.0], [200.0, 100.0]],
        }],
        &mut out,
    )
    .expect("16-stop gradient must succeed");

    let ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    let got_stops = ops
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeFill { node_id: 1, params } => match &params.paint {
                FrescoFillPaint::Linear { stops, .. } => Some(stops.clone()),
                _ => None,
            },
            _ => None,
        })
        .expect("missing 16-stop linear fill");
    assert_eq!(got_stops.len(), MAX_FILL_STOPS);
    let expected = srgb8_to_srgb_f32([0x80, 0x80, 0x80, 0x80]);
    for s in &got_stops {
        assert!(approx_rgba([s.r, s.g, s.b, s.a], expected, 1e-4));
        assert!((s.r - srgb_to_linear(0x80)).abs() > 0.2);
    }
}

#[test]
fn t2_fa2_04_disabled_control_tokens_full_opacity_light_and_dark() {
    let (mock, mut bridge) = spawn_bridge("t2-fa2-04", MockFrescodConfig::default()).unwrap();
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
    let font_id = decode_host_messages(&out)
        .unwrap()
        .into_iter()
        .find_map(|m| match m {
            HostMessage::FontReply(r) => Some(r.font_id),
            _ => None,
        })
        .unwrap();
    out.clear();

    for (ver, is_dark) in [(1u64, false), (2u64, true)] {
        let border = if is_dark {
            token("border_default").dark_srgb
        } else {
            token("border_default").light_srgb
        };
        let text = if is_dark {
            token("text_disabled").dark_srgb
        } else {
            token("text_disabled").light_srgb
        };
        mock.clear_ops();
        send_frame_step(
            &mut bridge,
            1,
            1,
            ver,
            200,
            80,
            FEATURE_SCENE_V2,
            &[],
            &[
                SceneOp::NodeSetGroup {
                    node_id: 1,
                    parent: None,
                    order: 0,
                    transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                    clip: None,
                    opacity: 1.0,
                    flags: 0,
                },
                SceneOp::NodeSetRectRounded {
                    node_id: 2,
                    z: 0,
                    x: 10.0,
                    y: 10.0,
                    w: 100.0,
                    h: 32.0,
                    radius: radius::SM,
                    rgba: border,
                },
                SceneOp::NodeSetTextRun {
                    node_id: 3,
                    font_id,
                    size_px: 15.0,
                    weight: 400,
                    x: 22.0,
                    y: 18.0,
                    rgba: text,
                    text: "Disabled".to_string(),
                },
            ],
            &mut out,
        )
        .expect("disabled control frame must succeed");

        let ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
        assert!(ops.iter().any(|o| matches!(
            &o.decoded,
            DecodedFrescoOp::SceneNodeGroup { node_id: 1, params } if (params.opacity - 1.0).abs() < 1e-6
        )));
        assert!(ops.iter().any(|o| match &o.decoded {
            DecodedFrescoOp::TextRunInstall(tr) if tr.node_id == 3 => {
                approx_rgba([tr.r, tr.g, tr.b, tr.a], srgb8_to_linear_rgba(text), 1e-4)
                    && (tr.a - 1.0).abs() < 1e-6
            }
            _ => false,
        }));
    }
}

#[test]
fn t2_fa2_05_zero_cta_window_vs_single_primary_cta_bound() {
    let (mock, mut bridge) = spawn_bridge("t2-fa2-05", MockFrescodConfig::default()).unwrap();
    let mut out = Vec::new();
    // Window with 0 CTAs (only neutral chrome) -> count == 0 <= 1.
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        320,
        200,
        FEATURE_SCENE_V2,
        &[],
        &[
            SceneOp::NodeSetRectRounded {
                node_id: 1,
                z: 0,
                x: 0.0,
                y: 0.0,
                w: 320.0,
                h: 200.0,
                radius: 0.0,
                rgba: token("bg_canvas").light_srgb,
            },
            SceneOp::NodeSetRectRounded {
                node_id: 2,
                z: 1,
                x: 16.0,
                y: 16.0,
                w: 96.0,
                h: 32.0,
                radius: radius::SM,
                rgba: token("bg_elevated").light_srgb,
            },
        ],
        &mut out,
    )
    .expect("zero-CTA window frame must succeed");
    assert_eq!(count_accent_fill_ctas(&mock.wait_for_frame_end(1, Duration::from_secs(1))), 0);

    // Window with 1 primary CTA -> count == 1 <= MAX_PRIMARY_CTAS_PER_WINDOW.
    mock.clear_ops();
    send_frame_step(
        &mut bridge,
        1,
        1,
        2,
        320,
        200,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetRectRounded {
            node_id: 3,
            z: 2,
            x: 200.0,
            y: 150.0,
            w: 96.0,
            h: 32.0,
            radius: radius::SM,
            rgba: token("accent_fill").light_srgb,
        }],
        &mut out,
    )
    .expect("single-CTA window frame must succeed");
    let ctas = count_accent_fill_ctas(&mock.wait_for_frame_end(1, Duration::from_secs(1)));
    assert_eq!(ctas, 1);
    assert!(ctas <= metrics::MAX_PRIMARY_CTAS_PER_WINDOW);
}

// ============================================================================
// FA3 Boundaries (5 tests)
// ============================================================================

#[test]
fn t2_fa3_01_font_open_name_length_and_control_char_boundaries() {
    for len in [1usize, MAX_FONT_NAME_BYTES] {
        let fo = FontOpen {
            req_id: 1,
            name: "a".repeat(len),
        };
        let b = fo.encode().unwrap();
        assert_eq!(FontOpen::decode(&b).unwrap(), fo);
    }

    for bad_name in [
        "".to_string(),
        "a".repeat(MAX_FONT_NAME_BYTES + 1),
        "font\0name".to_string(),
        "font\nname".to_string(),
        "font\rname".to_string(),
        "font\tname".to_string(),
        "font\x1Fname".to_string(),
        "font\x7Fname".to_string(),
    ] {
        assert!(
            FontOpen {
                req_id: 1,
                name: bad_name.clone()
            }
            .validate()
            .is_err(),
            "expected invalid font name {bad_name:?}"
        );
    }

    // Invalid UTF-8 bytes.
    let mut bad_utf8 = Vec::new();
    bad_utf8.extend_from_slice(&1u32.to_le_bytes());
    bad_utf8.extend_from_slice(&2u16.to_le_bytes());
    bad_utf8.extend_from_slice(&[0xFF, 0xFE]);
    assert!(matches!(FontOpen::decode(&bad_utf8), Err(WireError::InvalidUtf8)));
}

#[test]
fn t2_fa3_02_text_measure_and_text_run_size_weight_len_font_id_boundaries() {
    for (sz, w, len) in [
        (MIN_TEXT_SIZE_PX, 0u16, 0usize),
        (MAX_TEXT_SIZE_PX, 100u16, MAX_TEXT_RUN_BYTES),
        (15.0, 900u16, 12),
    ] {
        let tm = TextMeasure {
            req_id: 1,
            font_id: 1,
            size_px: sz,
            weight: w,
            text: "x".repeat(len),
        };
        assert_eq!(TextMeasure::decode(&tm.encode().unwrap()).unwrap(), tm);

        let tr = SceneOp::NodeSetTextRun {
            node_id: 1,
            font_id: 1,
            size_px: sz,
            weight: w,
            x: 0.0,
            y: 0.0,
            rgba: [0; 4],
            text: "x".repeat(len),
        };
        assert_eq!(SceneOp::decode(&tr.encode().unwrap()).unwrap(), tr);
    }

    let bad_combos = [
        (0u32, 14.0f32, 400u16, "ok".to_string()),
        (1, 0.999, 400, "ok".to_string()),
        (1, 512.001, 400, "ok".to_string()),
        (1, f32::NAN, 400, "ok".to_string()),
        (1, 14.0, 1, "ok".to_string()),
        (1, 14.0, 99, "ok".to_string()),
        (1, 14.0, 901, "ok".to_string()),
        (1, 14.0, 400, "a".repeat(MAX_TEXT_RUN_BYTES + 1)),
        (1, 14.0, 400, "bad\0nul".to_string()),
    ];
    for (fid, sz, w, txt) in bad_combos {
        assert!(TextMeasure {
            req_id: 1,
            font_id: fid,
            size_px: sz,
            weight: w,
            text: txt.clone()
        }
        .validate()
        .is_err());
        assert!(SceneOp::NodeSetTextRun {
            node_id: 1,
            font_id: fid,
            size_px: sz,
            weight: w,
            x: 0.0,
            y: 0.0,
            rgba: [0; 4],
            text: txt
        }
        .validate()
        .is_err());
    }
}

#[test]
fn t2_fa3_03_max_v2_fonts_per_conn_64_exhaustion_and_close_reuse() {
    let (_mock, mut bridge) = spawn_bridge("t2-fa3-03", MockFrescodConfig::default()).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut opened_ids = Vec::with_capacity(MAX_V2_FONTS_PER_CONN);

    for i in 0..MAX_V2_FONTS_PER_CONN {
        let mut out = Vec::new();
        bridge
            .handle_guest_message(
                GuestMessage::FontOpen(FontOpen {
                    req_id: (i + 1) as u32,
                    name: format!("test-font-{i}"),
                }),
                &mem,
                Some(&mut out),
                Instant::now(),
            )
            .unwrap_or_else(|e| panic!("FONT_OPEN #{i} must succeed: {e}"));
        let fid = decode_host_messages(&out)
            .unwrap()
            .into_iter()
            .find_map(|m| match m {
                HostMessage::FontReply(r) => Some(r.font_id),
                _ => None,
            })
            .expect("missing FontReply");
        assert!(fid > 0, "font #{i} must return font_id > 0");
        opened_ids.push(fid);
    }

    // 65th font must be rejected (either Err or FontReply with font_id == 0).
    let mut out65 = Vec::new();
    let res65 = bridge.handle_guest_message(
        GuestMessage::FontOpen(FontOpen {
            req_id: 65,
            name: "test-font-overflow".to_string(),
        }),
        &mem,
        Some(&mut out65),
        Instant::now(),
    );
    let rejected65 = match res65 {
        Err(_) => true,
        Ok(_) => decode_host_messages(&out65)
            .unwrap()
            .iter()
            .any(|m| matches!(m, HostMessage::FontReply(r) if r.req_id == 65 && r.font_id == 0)),
    };
    assert!(rejected65, "65th FONT_OPEN must be rejected cleanly");

    // Close 1 font -> 65th open now succeeds!
    let mut out_close = Vec::new();
    bridge
        .handle_guest_message(
            GuestMessage::FontClose {
                font_id: opened_ids[0],
            },
            &mem,
            Some(&mut out_close),
            Instant::now(),
        )
        .expect("FONT_CLOSE must succeed");

    let mut out_reuse = Vec::new();
    bridge
        .handle_guest_message(
            GuestMessage::FontOpen(FontOpen {
                req_id: 66,
                name: "test-font-reused".to_string(),
            }),
            &mem,
            Some(&mut out_reuse),
            Instant::now(),
        )
        .expect("FONT_OPEN after closing 1 slot must succeed");
    assert!(decode_host_messages(&out_reuse)
        .unwrap()
        .iter()
        .any(|m| matches!(m, HostMessage::FontReply(r) if r.req_id == 66 && r.font_id > 0)));
}

#[test]
fn t2_fa3_04_font_close_unknown_double_close_and_measure_on_closed_font() {
    let (_mock, mut bridge) = spawn_bridge("t2-fa3-04", MockFrescodConfig::default()).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();

    // Open and close a font cleanly.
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
    let fid = decode_host_messages(&out)
        .unwrap()
        .into_iter()
        .find_map(|m| match m {
            HostMessage::FontReply(r) => Some(r.font_id),
            _ => None,
        })
        .unwrap();
    bridge
        .handle_guest_message(
            GuestMessage::FontClose { font_id: fid },
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("first FONT_CLOSE must succeed");

    // Double close and unknown font_id close must fail cleanly without panic.
    assert!(
        bridge
            .handle_guest_message(
                GuestMessage::FontClose { font_id: fid },
                &mem,
                Some(&mut out),
                Instant::now(),
            )
            .is_err(),
        "double FONT_CLOSE must be rejected"
    );
    assert!(
        bridge
            .handle_guest_message(
                GuestMessage::FontClose { font_id: 4242 },
                &mem,
                Some(&mut out),
                Instant::now(),
            )
            .is_err(),
        "unknown FONT_CLOSE must be rejected"
    );
    assert!(
        bridge
            .handle_guest_message(
                GuestMessage::TextMeasure(TextMeasure {
                    req_id: 2,
                    font_id: fid,
                    size_px: 14.0,
                    weight: 400,
                    text: "closed".to_string(),
                }),
                &mem,
                Some(&mut out),
                Instant::now(),
            )
            .is_err(),
        "TEXT_MEASURE on closed font must be rejected"
    );
}

#[test]
fn t2_fa3_05_text_measure_reply_negative_width_and_non_finite_rejection() {
    let ok = TextMeasureReply {
        req_id: 1,
        width_px: 0.0,
        ascent_px: 11.0,
        descent_px: -3.5,
    };
    let b = ok.encode().unwrap();
    assert_eq!(b.len(), 16);
    assert_eq!(TextMeasureReply::decode(&b).unwrap(), ok);
    assert!(TextMeasureReply::decode(&b[..15]).is_err());
    let mut b17 = b.to_vec();
    b17.push(0);
    assert!(TextMeasureReply::decode(&b17).is_err());

    for bad in [
        TextMeasureReply { width_px: -0.1, ..ok },
        TextMeasureReply { width_px: f32::NAN, ..ok },
        TextMeasureReply { ascent_px: f32::INFINITY, ..ok },
        TextMeasureReply { descent_px: f32::NEG_INFINITY, ..ok },
    ] {
        assert!(bad.validate().is_err());
    }
}

// ============================================================================
// FA4 Boundaries (5 tests)
// ============================================================================

#[test]
fn t2_fa4_01_popup_open_place_geometry_side_align_grab_boundaries() {
    let ok_open = PopupOpen {
        popup_id: 1,
        parent_window: 1,
        anchor: [-MAX_SCENE_COORD, MAX_SCENE_COORD, 0.0, MAX_SCENE_COORD],
        side: popup_side::LEFT,
        align: popup_align::END,
        width: 1,
        height: MAX_SURFACE_DIM,
        grab: false,
    };
    assert_eq!(PopupOpen::decode(&ok_open.encode().unwrap()).unwrap(), ok_open);

    for bad in [
        PopupOpen { width: 0, ..ok_open },
        PopupOpen { height: MAX_SURFACE_DIM + 1, ..ok_open },
        PopupOpen { anchor: [0.0, 0.0, -1.0, 0.0], ..ok_open },
        PopupOpen { anchor: [MAX_SCENE_COORD + 1.0, 0.0, 0.0, 0.0], ..ok_open },
        PopupOpen { anchor: [f32::NAN, 0.0, 0.0, 0.0], ..ok_open },
        PopupOpen { side: 4, ..ok_open },
        PopupOpen { align: 3, ..ok_open },
    ] {
        assert!(bad.validate().is_err());
    }
    let mut raw = ok_open.encode().unwrap();
    raw[34] = 2; // invalid grab = 2
    assert!(PopupOpen::decode(&raw).is_err());

    let ok_place = PopupPlace {
        popup_id: 1,
        anchor: [0.0, 0.0, 0.0, 0.0],
        side: 3,
        align: 2,
        width: MAX_SURFACE_DIM,
        height: 1,
    };
    assert_eq!(PopupPlace::decode(&ok_place.encode().unwrap()).unwrap(), ok_place);
    assert!(PopupPlace { width: 0, ..ok_place }.validate().is_err());
}

#[test]
fn t2_fa4_02_popup_event_placed_vs_dismissed_discriminant_and_bounds() {
    let ok_placed = PopupEvent::Placed {
        popup_id: 1,
        x: -10.0,
        y: 20.0,
        width: 0.0,
        height: 0.0,
        side: 3,
    };
    let pb = ok_placed.encode().unwrap();
    assert_eq!(pb.len(), 22);
    assert_eq!(PopupEvent::decode(&pb).unwrap(), ok_placed);

    let ok_dis = PopupEvent::Dismissed {
        popup_id: 1,
        reason: 2,
    };
    assert_eq!(PopupEvent::decode(&ok_dis.encode().unwrap()).unwrap(), ok_dis);

    // Invalid discriminants 0 and 3, length 21 and 23.
    let mut raw0 = pb;
    raw0[4] = 0;
    assert!(PopupEvent::decode(&raw0).is_err());
    let mut raw3 = pb;
    raw3[4] = 3;
    assert!(PopupEvent::decode(&raw3).is_err());
    assert!(PopupEvent::decode(&pb[..21]).is_err());
    let mut raw23 = pb.to_vec();
    raw23.push(0);
    assert!(PopupEvent::decode(&raw23).is_err());

    assert!(PopupEvent::Placed {
        popup_id: 1,
        x: 0.0,
        y: 0.0,
        width: 10.0,
        height: 10.0,
        side: 4,
    }
    .validate()
    .is_err());
    assert!(PopupEvent::Placed {
        popup_id: 1,
        x: 0.0,
        y: 0.0,
        width: -1.0,
        height: 10.0,
        side: 0,
    }
    .validate()
    .is_err());
    assert!(PopupEvent::Placed {
        popup_id: 1,
        x: f32::NAN,
        y: 0.0,
        width: 10.0,
        height: 10.0,
        side: 0,
    }
    .validate()
    .is_err());
    assert!(PopupEvent::Dismissed { popup_id: 1, reason: 3 }.validate().is_err());
}

#[test]
fn t2_fa4_03_max_v2_popups_per_conn_16_cap_and_close_reuse() {
    let (_mock, mut bridge) = spawn_bridge("t2-fa4-03", MockFrescodConfig::default()).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();
    let _ = bridge.ensure_window(1, 800, 600).unwrap();

    for i in 0..MAX_V2_POPUPS_PER_CONN {
        bridge
            .handle_guest_message(
                GuestMessage::PopupOpen(PopupOpen {
                    popup_id: 100 + i as u32,
                    parent_window: 1,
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
            .unwrap_or_else(|e| panic!("POPUP_OPEN #{i} must succeed: {e}"));
    }

    // 17th popup must be rejected cleanly.
    assert!(
        bridge
            .handle_guest_message(
                GuestMessage::PopupOpen(PopupOpen {
                    popup_id: 200,
                    parent_window: 1,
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
            .is_err(),
        "17th POPUP_OPEN must exceed MAX_V2_POPUPS_PER_CONN=16"
    );

    // Close 1 popup -> next open succeeds.
    bridge
        .handle_guest_message(
            GuestMessage::PopupClose { popup_id: 100 },
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("POPUP_CLOSE must succeed");
    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 201,
                parent_window: 1,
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
        .expect("POPUP_OPEN after closing 1 slot must succeed");
}

#[test]
fn t2_fa4_04_duplicate_popup_id_unknown_parent_and_unknown_place_close() {
    let (mock, mut bridge) = spawn_bridge("t2-fa4-04", MockFrescodConfig::default()).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();
    let _ = bridge.ensure_window(1, 640, 480).unwrap();

    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 10,
                parent_window: 1,
                anchor: [0.0, 0.0, 10.0, 10.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 100,
                height: 80,
                grab: true,
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("initial POPUP_OPEN must succeed");

    // Duplicate popup_id.
    assert!(bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 10,
                parent_window: 1,
                anchor: [0.0, 0.0, 10.0, 10.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 100,
                height: 80,
                grab: true,
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .is_err());

    // Unknown parent_window = 999.
    assert!(bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 11,
                parent_window: 999,
                anchor: [0.0, 0.0, 10.0, 10.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 100,
                height: 80,
                grab: true,
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .is_err());

    // POPUP_PLACE on nonexistent popup_id = 777 must error.
    assert!(bridge
        .handle_guest_message(
            GuestMessage::PopupPlace(PopupPlace {
                popup_id: 777,
                anchor: [0.0, 0.0, 0.0, 0.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 100,
                height: 80,
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .is_err());

    // POPUP_CLOSE on nonexistent/already-dismissed popup_id = 777 must succeed
    // idempotently without emitting any OP_WINDOW_DESTROY (handles compositor
    // PopupDismissed vs in-flight POPUP_CLOSE race consistently with t3_04/t4_s3).
    mock.clear_ops();
    bridge
        .handle_guest_message(
            GuestMessage::PopupClose { popup_id: 777 },
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("POPUP_CLOSE on unknown/already-dismissed popup_id must be idempotent Ok");

    // POPUP_CLOSE targeting live non-popup top-level window 1 MUST return Err.
    assert!(
        bridge
            .handle_guest_message(
                GuestMessage::PopupClose { popup_id: 1 },
                &mem,
                Some(&mut out),
                Instant::now(),
            )
            .is_err(),
        "POPUP_CLOSE targeting live non-popup top-level window 1 must fail"
    );
    assert!(
        bridge.fresco_window_id(1).is_some(),
        "top-level window 1 must remain live after rejected POPUP_CLOSE"
    );
    std::thread::sleep(Duration::from_millis(30));
    let destroys: Vec<_> = mock
        .snapshot_ops()
        .into_iter()
        .filter(|o| matches!(o.decoded, DecodedFrescoOp::WindowDestroy { .. }))
        .collect();
    assert!(
        destroys.is_empty(),
        "unknown/rejected POPUP_CLOSE must emit zero OP_WINDOW_DESTROY ops, got {destroys:?}"
    );
}

#[test]
fn t2_fa4_05_parent_window_close_reaps_child_popups() {
    let (mock, mut bridge) = spawn_bridge("t2-fa4-05", MockFrescodConfig::default()).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();
    let _ = bridge.ensure_window(2, 640, 480).unwrap();

    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 5,
                parent_window: 2,
                anchor: [20.0, 20.0, 40.0, 20.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 140,
                height: 100,
                grab: true,
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("POPUP_OPEN must succeed");
    let popup_fwin = bridge.fresco_window_id(5).expect("popup 5 fresco id");

    bridge
        .handle_guest_message(
            GuestMessage::WindowClose { window: 2 },
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("WINDOW_CLOSE on parent must succeed");

    assert!(
        bridge.fresco_window_id(5).is_none(),
        "child popup 5 must be reaped when parent window 2 closes"
    );
    let ops = mock.wait_until(Duration::from_secs(1), |ops| {
        ops.iter().any(|o| matches!(
            &o.decoded,
            DecodedFrescoOp::WindowDestroy(d) if d.window_id == popup_fwin
        ))
    });
    assert!(ops.iter().any(|o| matches!(
        &o.decoded,
        DecodedFrescoOp::WindowDestroy(d) if d.window_id == popup_fwin
    )));
}

// ============================================================================
// FA5 Boundaries (5 tests)
// ============================================================================

#[test]
fn t2_fa5_01_appearance_wire_exact_bounds() {
    for (scheme, hc, tsm) in [
        (0u32, false, 0u32),
        (1, true, MIN_TEXT_SIZE_MILLI),
        (1, false, MAX_TEXT_SIZE_MILLI),
    ] {
        let a = Appearance {
            scheme,
            high_contrast: hc,
            accent: 0,
            text_size_milli: tsm,
            host_features: 0,
        };
        let b = a.encode().unwrap();
        assert_eq!(b.len(), 17);
        assert_eq!(Appearance::decode(&b).unwrap(), a);
    }

    assert!(Appearance {
        scheme: 2,
        high_contrast: false,
        accent: 0,
        text_size_milli: 1000,
        host_features: 0,
    }
    .validate()
    .is_err());

    for bad_tsm in [1u32, MIN_TEXT_SIZE_MILLI - 1, MAX_TEXT_SIZE_MILLI + 1] {
        assert!(Appearance {
            scheme: 0,
            high_contrast: false,
            accent: 0,
            text_size_milli: bad_tsm,
            host_features: 0,
        }
        .validate()
        .is_err());
    }

    let ok = Appearance {
        scheme: 0,
        high_contrast: false,
        accent: 0,
        text_size_milli: 1000,
        host_features: 0,
    }
    .encode()
    .unwrap();
    let mut bad_hc = ok;
    bad_hc[4] = 2;
    assert!(Appearance::decode(&bad_hc).is_err());
    assert!(Appearance::decode(&ok[..16]).is_err());
    let mut b18 = ok.to_vec();
    b18.push(0);
    assert!(Appearance::decode(&b18).is_err());
}

#[test]
fn t2_fa5_02_manifest_invalid_appearance_values_and_deny_unknown_fields() {
    // Unknown top-level key must always fail under #[serde(deny_unknown_fields)].
    let unknown_only = base_manifest_toml("theme = \"dark\"");
    assert!(matches!(
        PeregrinusManifest::parse(&unknown_only),
        Err(ManifestError::Toml(_))
    ));

    // Valid light-only must parse, whereas invalid enum spellings and extra unknown keys must fail.
    let valid_light = base_manifest_toml("appearance = \"light-only\"");
    assert_eq!(
        parse_manifest_appearance(&valid_light).expect("light-only must parse").as_deref(),
        Some("light-only")
    );

    for bad_extra in [
        "appearance = \"dark-only\"",
        "appearance = \"LightOnly\"",
        "appearance = \"\"",
        "appearance = \"light-only\"\nbogus = true",
    ] {
        let toml = base_manifest_toml(bad_extra);
        assert!(
            matches!(PeregrinusManifest::parse(&toml), Err(ManifestError::Toml(_))),
            "expected ManifestError::Toml for {bad_extra:?}"
        );
    }
}

#[test]
fn t2_fa5_03_appearance_preserves_high_contrast_text_size_and_host_features() {
    // Verify light-only manifest parses AND `with_force_light_only(true)` clamps BOTH
    // initial OP_APPEARANCE(Dark) and live Event::Appearance(Dark) to LIGHT while
    // preserving high_contrast, accent, text_size_milli, and host_features.
    let toml = base_manifest_toml("appearance = \"light-only\"");
    assert_eq!(
        parse_manifest_appearance(&toml)
            .expect("light-only must parse")
            .as_deref(),
        Some("light-only")
    );

    let cfg = MockFrescodConfig {
        initial_appearance: AppearancePayload {
            scheme: APPEARANCE_DARK,
            high_contrast: true,
            accent: 3,
            text_size_milli: 1500,
        },
        ..MockFrescodConfig::default()
    };
    let (mock, bridge) = spawn_bridge("t2-fa5-03", cfg).unwrap();
    let bridge = bridge.with_force_light_only(true);
    let mut sess = StreamBridgeSession::start(bridge, 1, 1).unwrap();

    // 1. Initial OP_APPEARANCE(Dark) clamped to LIGHT with non-scheme fields preserved.
    let init_msgs = sess.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Appearance(_)))
    });
    assert!(
        init_msgs.iter().any(|m| matches!(
            m,
            HostMessage::Appearance(a)
                if a.scheme == appearance_scheme::LIGHT
                    && a.high_contrast
                    && a.accent == 3
                    && a.text_size_milli == 1500
                    && (a.host_features & FEATURE_SCENE_V2) != 0
        )),
        "initial Dark appearance must clamp to LIGHT while preserving fields, got {init_msgs:?}"
    );

    // 2. Live Event::Appearance(Dark) also clamped to LIGHT with updated fields preserved.
    mock.inject_appearance(AppearancePayload {
        scheme: APPEARANCE_DARK,
        high_contrast: true,
        accent: 5,
        text_size_milli: 1750,
    });
    let live_msgs = sess.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Appearance(_)))
    });
    assert!(
        live_msgs.iter().any(|m| matches!(
            m,
            HostMessage::Appearance(a)
                if a.scheme == appearance_scheme::LIGHT
                    && a.high_contrast
                    && a.accent == 5
                    && a.text_size_milli == 1750
                    && (a.host_features & FEATURE_SCENE_V2) != 0
        )),
        "live Dark appearance must clamp to LIGHT while preserving fields, got {live_msgs:?}"
    );
    let _ = sess.finish();
}

#[test]
fn t2_fa5_04_rapid_20x_theme_flip_stress_no_deadlock_or_leak() {
    let (mock, mut bridge) = spawn_bridge("t2-fa5-04", MockFrescodConfig::default()).unwrap();
    let _ = bridge.ensure_window(1, 320, 240).unwrap();

    for step in 0..20u32 {
        let scheme = if step % 2 == 0 {
            APPEARANCE_DARK
        } else {
            APPEARANCE_LIGHT
        };
        mock.inject_appearance(AppearancePayload {
            scheme,
            high_contrast: false,
            accent: 0,
            text_size_milli: 1000,
        });
    }

    let mut received = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && received.len() < 20 {
        let mut out = Vec::new();
        let _ = bridge.poll_fresco_events(&mut out, Instant::now());
        for m in decode_host_messages(&out).unwrap() {
            if let HostMessage::Appearance(a) = m {
                received.push(a);
            }
        }
        if received.len() < 20 {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    assert_eq!(received.len(), 20, "all 20 live appearance toggles must arrive");
    assert_eq!(received.last().unwrap().scheme, appearance_scheme::LIGHT);

    // Final render after rapid toggles succeeds cleanly.
    let mut out = Vec::new();
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        320,
        240,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetRectRounded {
            node_id: 1,
            z: 0,
            x: 0.0,
            y: 0.0,
            w: 320.0,
            h: 240.0,
            radius: 0.0,
            rgba: token("bg_canvas").light_srgb,
        }],
        &mut out,
    )
    .expect("final render after 20 flips must succeed");
}

#[test]
fn t2_fa5_05_manifest_hostile_limits_and_zero_text_size_milli_safe_fallback() {
    // Oversize manifest (> MAX_MANIFEST_BYTES) rejected before TOML parsing.
    let huge = "a".repeat(MAX_MANIFEST_BYTES + 1);
    assert!(matches!(
        PeregrinusManifest::parse(&huge),
        Err(ManifestError::ManifestTooLarge { .. })
    ));

    // Unsupported schema and absolute entrypoint rejected.
    assert!(matches!(
        PeregrinusManifest::parse(
            "schema = 2\ntarget = \"windows-x86_64\"\nmode = \"gui\"\nentrypoint = \"a.exe\"\n"
        ),
        Err(ManifestError::UnsupportedSchema(2))
    ));
    assert!(matches!(
        PeregrinusManifest::parse(
            "schema = 1\ntarget = \"windows-x86_64\"\nmode = \"gui\"\nentrypoint = \"/etc/passwd\"\n"
        ),
        Err(ManifestError::InvalidPath { .. })
    ));

    // Bridge handles AppearancePayload with text_size_milli == 0 (unset -> 100%) safely.
    let cfg = MockFrescodConfig {
        initial_appearance: AppearancePayload {
            scheme: APPEARANCE_LIGHT,
            high_contrast: false,
            accent: 0,
            text_size_milli: 0,
        },
        ..MockFrescodConfig::default()
    };
    let (_mock, bridge) = spawn_bridge("t2-fa5-05", cfg).unwrap();
    let mut sess = StreamBridgeSession::start(bridge, 1, 1).unwrap();
    let msgs = sess.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Appearance(_)))
    });
    assert!(msgs.iter().any(|m| matches!(
        m,
        HostMessage::Appearance(a) if a.scheme == appearance_scheme::LIGHT && (a.text_size_milli == 0 || a.text_size_milli == 1000)
    )));
    let _ = sess.finish();
}

// ============================================================================
// FA6 Boundaries (5 tests)
// ============================================================================

#[test]
fn t2_fa6_01_app_menu_exact_section_item_string_caps() {
    // Max-valid: 64 B app_name, 8 sections, 64 B title, 32 items, 128 B label.
    let max_menu = AppMenuMessage {
        window: 1,
        app_name: "A".repeat(MAX_APP_MENU_NAME_BYTES),
        sections: (0..MAX_APP_MENU_SECTIONS)
            .map(|_| AppMenuSection {
                title: "T".repeat(MAX_APP_MENU_TITLE_BYTES),
                items: (0..MAX_APP_MENU_ITEMS)
                    .map(|_| AppMenuItem::Action {
                        label: "L".repeat(MAX_APP_MENU_LABEL_BYTES),
                        enabled: true,
                    })
                    .collect(),
            })
            .collect(),
    };
    let mb = max_menu.encode().unwrap();
    assert!(mb.len() < 36 * 1024);
    assert_eq!(AppMenuMessage::decode(&mb).unwrap(), max_menu);

    // Over-cap rejections.
    assert!(AppMenuMessage {
        window: 1,
        app_name: "A".repeat(MAX_APP_MENU_NAME_BYTES + 1),
        sections: vec![],
    }
    .validate()
    .is_err());

    assert!(AppMenuMessage {
        window: 1,
        app_name: "ok".into(),
        sections: (0..=MAX_APP_MENU_SECTIONS)
            .map(|i| AppMenuSection {
                title: format!("S{i}"),
                items: vec![],
            })
            .collect(),
    }
    .validate()
    .is_err());

    assert!(AppMenuMessage {
        window: 1,
        app_name: "ok".into(),
        sections: vec![AppMenuSection {
            title: "".into(),
            items: vec![],
        }],
    }
    .validate()
    .is_err());

    assert!(AppMenuMessage {
        window: 1,
        app_name: "ok".into(),
        sections: vec![AppMenuSection {
            title: "T".repeat(MAX_APP_MENU_TITLE_BYTES + 1),
            items: vec![],
        }],
    }
    .validate()
    .is_err());

    assert!(AppMenuMessage {
        window: 1,
        app_name: "ok".into(),
        sections: vec![AppMenuSection {
            title: "File".into(),
            items: (0..=MAX_APP_MENU_ITEMS)
                .map(|_| AppMenuItem::Separator)
                .collect(),
        }],
    }
    .validate()
    .is_err());

    assert!(AppMenuMessage {
        window: 1,
        app_name: "ok".into(),
        sections: vec![AppMenuSection {
            title: "File".into(),
            items: vec![AppMenuItem::Action {
                label: "L".repeat(MAX_APP_MENU_LABEL_BYTES + 1),
                enabled: true,
            }],
        }],
    }
    .validate()
    .is_err());

    // Control characters in app_name / title / label.
    assert!(AppMenuMessage {
        window: 1,
        app_name: "bad\nname".into(),
        sections: vec![],
    }
    .validate()
    .is_err());
    assert!(AppMenuMessage {
        window: 1,
        app_name: "ok".into(),
        sections: vec![AppMenuSection {
            title: "bad\0title".into(),
            items: vec![],
        }],
    }
    .validate()
    .is_err());
}

#[test]
fn t2_fa6_02_app_menu_item_kind_and_flag_mutual_exclusion() {
    // Check (1) and Radio (2) accept all flags 0..=3.
    for (kind, enabled, checked) in [
        (1u8, false, false),
        (1, true, false),
        (1, false, true),
        (1, true, true),
        (2, true, true),
    ] {
        let item = if kind == 1 {
            AppMenuItem::Check {
                label: "Item".into(),
                enabled,
                checked,
            }
        } else {
            AppMenuItem::Radio {
                label: "Item".into(),
                enabled,
                checked,
            }
        };
        let m = AppMenuMessage {
            window: 1,
            app_name: "App".into(),
            sections: vec![AppMenuSection {
                title: "View".into(),
                items: vec![item],
            }],
        };
        assert_eq!(AppMenuMessage::decode(&m.encode().unwrap()).unwrap(), m);
    }

    // Raw wire checks for forbidden Action+checked, Separator+flags, Separator+label, flags=0x04, kind=4.
    let build_raw_item = |kind: u8, flags: u8, label: &[u8]| -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&1u32.to_le_bytes()); // window
        b.extend_from_slice(&0u16.to_le_bytes()); // app_name_len = 0
        b.push(1u8); // 1 section
        b.extend_from_slice(&4u16.to_le_bytes());
        b.extend_from_slice(b"File");
        b.push(1u8); // 1 item
        b.push(kind);
        b.push(flags);
        b.extend_from_slice(&(label.len() as u16).to_le_bytes());
        b.extend_from_slice(label);
        b
    };

    assert!(AppMenuMessage::decode(&build_raw_item(0, 0x02, b"Open")).is_err()); // Action + checked
    assert!(AppMenuMessage::decode(&build_raw_item(0, 0x03, b"Open")).is_err()); // Action + enabled|checked
    assert!(AppMenuMessage::decode(&build_raw_item(3, 0x01, b"")).is_err());     // Separator + enabled
    assert!(AppMenuMessage::decode(&build_raw_item(3, 0x02, b"")).is_err());     // Separator + checked
    assert!(AppMenuMessage::decode(&build_raw_item(3, 0x00, b"---")).is_err());  // Separator + label
    assert!(AppMenuMessage::decode(&build_raw_item(1, 0x04, b"Chk")).is_err());  // Unknown flag bit
    assert!(AppMenuMessage::decode(&build_raw_item(4, 0x00, b"Bad")).is_err());  // Unknown kind = 4
}

#[test]
fn t2_fa6_03_forum_status_denied_graceful_degradation() {
    let status = MockForumStatusServer::spawn(MockForumStatusMode::Denied {
        message: "missing status-item capability".to_string(),
    })
    .unwrap();
    let client_opt = ForumMenuClient::try_connect_path(status.path());

    // Either try_connect_path returns None immediately on Denied, OR returns a client
    // whose poll/set marks is_available() == false without panicking!
    let (_mock, mut bridge) = spawn_bridge("t2-fa6-03", MockFrescodConfig::default()).unwrap();
    if let Some(mut c) = client_opt {
        let _ = c.set_app_menu(&AppMenuMessage {
            window: 1,
            app_name: "App".into(),
            sections: vec![AppMenuSection {
                title: "File".into(),
                items: vec![AppMenuItem::Action {
                    label: "Open".into(),
                    enabled: true,
                }],
            }],
        });
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline && c.is_available() {
            let _ = c.poll_picked();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !c.is_available(),
            "ForumMenuClient must degrade to unavailable after FromStatus::Denied"
        );
        bridge.set_forum_menu(c);
        assert!(!bridge.has_forum_menu());
    }

    // Bridge must still render in-window scene frames cleanly after denial.
    let mut out = Vec::new();
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        320,
        200,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetRectRounded {
            node_id: 1,
            z: 0,
            x: 0.0,
            y: 0.0,
            w: 320.0,
            h: metrics::MENU_ITEM_HEIGHT,
            radius: 0.0,
            rgba: token("bg_surface").light_srgb,
        }],
        &mut out,
    )
    .expect("in-window fallback render must succeed after forum-status Denied");
}

#[test]
fn t2_fa6_04_mid_session_forum_status_disconnect_epipe_eof() {
    let status = MockForumStatusServer::spawn(MockForumStatusMode::Normal).unwrap();
    let client = ForumMenuClient::try_connect_path(status.path())
        .expect("ForumMenuClient must connect to live server");
    let (mock, mut bridge) =
        spawn_bridge_with_forum_menu("t2-fa6-04", MockFrescodConfig::default(), client).unwrap();
    assert!(bridge.has_forum_menu());

    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();
    bridge
        .handle_guest_message(
            GuestMessage::AppMenu(AppMenuMessage {
                window: 1,
                app_name: "App".into(),
                sections: vec![AppMenuSection {
                    title: "File".into(),
                    items: vec![AppMenuItem::Action {
                        label: "Open".into(),
                        enabled: true,
                    }],
                }],
            }),
            &mem,
            Some(&mut out),
            Instant::now(),
        )
        .expect("initial SetAppMenu must succeed");
    assert_eq!(status.wait_for_recorded(1, Duration::from_secs(1)).len(), 1);

    // Force peer disconnect mid-session.
    status.force_disconnect();
    std::thread::sleep(Duration::from_millis(50));

    // Subsequent poll or SetAppMenu must NOT panic or crash window rendering.
    let _ = bridge.poll_fresco_events(&mut out, Instant::now());
    let _ = bridge.handle_guest_message(
        GuestMessage::AppMenu(AppMenuMessage {
            window: 1,
            app_name: "App".into(),
            sections: vec![],
        }),
        &mem,
        Some(&mut out),
        Instant::now(),
    );
    assert!(
        !bridge.has_forum_menu(),
        "bridge must clear has_forum_menu() once forum-status.sock disconnects"
    );

    // Window continues rendering cleanly.
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        320,
        240,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetRectRounded {
            node_id: 1,
            z: 0,
            x: 0.0,
            y: 0.0,
            w: 320.0,
            h: 240.0,
            radius: 0.0,
            rgba: token("bg_canvas").light_srgb,
        }],
        &mut out,
    )
    .expect("app window must survive forum-status.sock disconnect");
    assert!(!mock.snapshot_ops().is_empty());
}

#[test]
fn t2_fa6_05_immediate_eof_forum_status_server_triggers_safe_fallback() {
    let status = MockForumStatusServer::spawn(MockForumStatusMode::ImmediateEof).unwrap();
    let client_opt = ForumMenuClient::try_connect_path(status.path());
    let (_mock, mut bridge) = spawn_bridge("t2-fa6-05", MockFrescodConfig::default()).unwrap();
    if let Some(mut c) = client_opt {
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline && c.is_available() {
            let _ = c.poll_picked();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !c.is_available(),
            "ImmediateEof socket must degrade cleanly to unavailable"
        );
        bridge.set_forum_menu(c);
    }
    assert!(!bridge.has_forum_menu());

    let mut sess = StreamBridgeSession::start(bridge, 1, 1).unwrap();
    let init = sess.read_until(Duration::from_millis(500), |ms| {
        ms.iter().any(|m| matches!(m, HostMessage::Appearance(_)))
    });
    assert!(
        init.iter().any(|m| matches!(
            m,
            HostMessage::Appearance(a) if (a.host_features & FEATURE_APP_MENU) == 0
        )),
        "FEATURE_APP_MENU must not be advertised after ImmediateEof"
    );
    let _ = sess.finish();
}

// ============================================================================
// FA7 Boundaries (5 tests)
// ============================================================================

#[test]
fn t2_fa7_01_focus_invalid_lengths_and_out_of_range_focused_cause() {
    // Reject lengths 5 and 8.
    assert!(InputEvent::decode(&[5, 1, 0, 0, 0]).is_err());
    assert!(InputEvent::decode(&[5, 1, 0, 0, 0, 1, 2, 0]).is_err());
    // Reject focused = 2.
    assert!(InputEvent::decode(&[5, 1, 0, 0, 0, 2]).is_err());
    // Reject cause = 5 and 0xFF.
    assert!(InputEvent::decode(&[5, 1, 0, 0, 0, 1, 5]).is_err());
    assert!(InputEvent::decode(&[5, 1, 0, 0, 0, 1, 0xFF]).is_err());

    // 7 B payload with cause=0 decodes to cause=0, and re-encodes as canonical 6 B.
    let decoded = InputEvent::decode(&[5, 1, 0, 0, 0, 1, 0]).unwrap();
    assert_eq!(
        decoded,
        InputEvent::Focus {
            window: 1,
            focused: true,
            cause: focus_cause::UNKNOWN
        }
    );
    assert_eq!(decoded.encode().unwrap().len(), 6);
}

#[test]
fn t2_fa7_02_program_and_remote_focus_causes_forwarded_distinctly_without_ring() {
    let (mock, mut bridge) = spawn_bridge("t2-fa7-02", MockFrescodConfig::default()).unwrap();
    let fwin = bridge.ensure_window(1, 320, 200).unwrap();
    let mut out = Vec::new();

    for cause in [fresco_focus_cause::PROGRAM, fresco_focus_cause::REMOTE] {
        mock.inject_focus_changed(WindowFocusChangedEvent {
            window_id: fwin,
            gained: true,
            cause,
        });
    }
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        let _ = bridge.poll_fresco_events(&mut out, Instant::now());
        if decode_host_messages(&out).unwrap().len() >= 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let msgs = decode_host_messages(&out).unwrap();
    assert!(msgs.iter().any(|m| matches!(
        m,
        HostMessage::Input(InputEvent::Focus {
            window: 1,
            focused: true,
            cause: focus_cause::PROGRAM
        })
    )));
    assert!(msgs.iter().any(|m| matches!(
        m,
        HostMessage::Input(InputEvent::Focus {
            window: 1,
            focused: true,
            cause: focus_cause::REMOTE
        })
    )));
}

#[test]
fn t2_fa7_03_focus_ring_corner_radius_equals_body_plus_offset() {
    let (mock, mut bridge) = spawn_bridge("t2-fa7-03", MockFrescodConfig::default()).unwrap();
    let mut out = Vec::new();
    // Button (body radius 6) -> inner 7, outer 9; Edit (body radius 4) -> inner 5, outer 7.
    let pairs: [(u32, f32); 2] = [(10, radius::SM), (20, radius::XS)];
    for (base_id, body_r) in pairs {
        mock.clear_ops();
        send_frame_step(
            &mut bridge,
            1,
            1,
            base_id as u64,
            320,
            200,
            FEATURE_SCENE_V2,
            &[],
            &[
                SceneOp::NodeSetRectRounded {
                    node_id: base_id,
                    z: 0,
                    x: 17.0,
                    y: 17.0,
                    w: 106.0,
                    h: 38.0,
                    radius: body_r + metrics::FOCUS_RING_HALO_OFFSET,
                    rgba: token("accent_bg").light_srgb,
                },
                SceneOp::NodeSetRectRounded {
                    node_id: base_id + 1,
                    z: 1,
                    x: 19.0,
                    y: 19.0,
                    w: 102.0,
                    h: 34.0,
                    radius: body_r + metrics::FOCUS_RING_STROKE_OFFSET,
                    rgba: token("focus_ring").light_srgb,
                },
                SceneOp::NodeSetRectRounded {
                    node_id: base_id + 2,
                    z: 2,
                    x: 20.0,
                    y: 20.0,
                    w: 100.0,
                    h: 32.0,
                    radius: body_r,
                    rgba: token("bg_elevated").light_srgb,
                },
            ],
            &mut out,
        )
        .expect("focus ring radius frame must succeed");

        let ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
        let radius_by_w = |target_w: f32| {
            ops.iter()
                .find_map(|o| match &o.decoded {
                    DecodedFrescoOp::SceneNodeRect { params, .. }
                        if (params.w - target_w).abs() < 1e-4 =>
                    {
                        Some(params.radius)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing rect with width={target_w}"))
        };
        assert!((radius_by_w(106.0) - (body_r + 3.0)).abs() < 1e-4);
        assert!((radius_by_w(102.0) - (body_r + 1.0)).abs() < 1e-4);
        assert!((radius_by_w(100.0) - body_r).abs() < 1e-4);
    }
}

#[test]
fn t2_fa7_04_focus_ring_never_alters_control_box_or_sibling_layout() {
    let (mock, mut bridge) = spawn_bridge("t2-fa7-04", MockFrescodConfig::default()).unwrap();
    let mut out = Vec::new();
    let btn1 = SceneOp::NodeSetRectRounded {
        node_id: 1,
        z: 2,
        x: 24.0,
        y: 40.0,
        w: 96.0,
        h: 32.0,
        radius: radius::SM,
        rgba: token("accent_fill").light_srgb,
    };
    let btn2 = SceneOp::NodeSetRectRounded {
        node_id: 2,
        z: 2,
        x: 132.0,
        y: 40.0,
        w: 96.0,
        h: 32.0,
        radius: radius::SM,
        rgba: token("bg_elevated").light_srgb,
    };

    // Frame 1: unfocused.
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        300,
        120,
        FEATURE_SCENE_V2,
        &[],
        &[btn1.clone(), btn2.clone()],
        &mut out,
    )
    .expect("unfocused frame");
    let before = mock.wait_for_frame_end(1, Duration::from_secs(1));

    // Frame 2: keyboard-focused with outer ring nodes 10/11 added behind btn1.
    mock.clear_ops();
    send_frame_step(
        &mut bridge,
        1,
        1,
        2,
        300,
        120,
        FEATURE_SCENE_V2,
        &[],
        &[
            SceneOp::NodeSetRectRounded {
                node_id: 10,
                z: 0,
                x: 21.0,
                y: 37.0,
                w: 102.0,
                h: 38.0,
                radius: radius::SM + 3.0,
                rgba: token("accent_bg").light_srgb,
            },
            SceneOp::NodeSetRectRounded {
                node_id: 11,
                z: 1,
                x: 23.0,
                y: 39.0,
                w: 98.0,
                h: 34.0,
                radius: radius::SM + 1.0,
                rgba: token("focus_ring").light_srgb,
            },
            btn1,
            btn2,
        ],
        &mut out,
    )
    .expect("focused frame");
    let after = mock.wait_for_frame_end(1, Duration::from_secs(1));

    for nid in [1u32, 2u32] {
        let b = before
            .iter()
            .find_map(|o| match &o.decoded {
                DecodedFrescoOp::SceneNodeRect { node_id, params } if *node_id == nid => {
                    Some((params.x, params.y, params.w, params.h))
                }
                _ => None,
            })
            .unwrap();
        let a = after
            .iter()
            .find_map(|o| match &o.decoded {
                DecodedFrescoOp::SceneNodeRect { node_id, params } if *node_id == nid => {
                    Some((params.x, params.y, params.w, params.h))
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(b, a, "control {nid} geometry must be bit-identical on focus");
    }
}

#[test]
fn t2_fa7_05_caret_advances_monotonically_with_text_measure_and_clears_on_blur() {
    let (mock, mut bridge) = spawn_bridge("t2-fa7-05", MockFrescodConfig::default()).unwrap();
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();
    bridge
        .handle_guest_message(
            GuestMessage::FontOpen(FontOpen {
                req_id: 1,
                name: font_alias::MONO.to_string(),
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

    let mut caret_xs = Vec::new();
    for (idx, txt) in ["", "A", "Atrium"].iter().enumerate() {
        out.clear();
        bridge
            .handle_guest_message(
                GuestMessage::TextMeasure(TextMeasure {
                    req_id: (idx + 10) as u32,
                    font_id: fid,
                    size_px: 15.0,
                    weight: 400,
                    text: (*txt).to_string(),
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
        let cx = 12.0 + w; // 12 px left padding
        caret_xs.push(cx);
        send_frame_step(
            &mut bridge,
            1,
            1,
            (idx + 1) as u64,
            320,
            80,
            FEATURE_SCENE_V2,
            &[],
            &[SceneOp::NodeSetRectRounded {
                node_id: 50,
                z: 2,
                x: cx,
                y: 16.0,
                w: metrics::CARET_WIDTH,
                h: 20.0,
                radius: 0.0,
                rgba: token("accent_fg").light_srgb,
            }],
            &mut out,
        )
        .expect("caret advance frame");
    }
    assert!(caret_xs[0] == 12.0 && caret_xs[1] > caret_xs[0] && caret_xs[2] > caret_xs[1]);

    let prior = mock.wait_for_frame_end(3, Duration::from_secs(1));
    let caret_fresco_id = prior
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeRect { node_id, params }
                if (params.w - metrics::CARET_WIDTH).abs() < 1e-4 =>
            {
                Some(*node_id)
            }
            _ => None,
        })
        .expect("missing caret node id from prior frame");
    // Blur -> NodeClear removes caret node.
    mock.clear_ops();
    send_frame_step(
        &mut bridge,
        1,
        1,
        4,
        320,
        80,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeClear { node_id: 50 }],
        &mut out,
    )
    .expect("caret clear on blur");
    assert!(mock
        .wait_for_frame_end(1, Duration::from_secs(1))
        .iter()
        .any(|o| matches!(o.decoded, DecodedFrescoOp::SceneNodeClear(ref c) if c.node_id == caret_fresco_id)));
}

// ============================================================================
// FA8 Boundaries (5 tests)
// ============================================================================

#[test]
fn t2_fa8_01_texture_xf_determinant_and_linear_transform_boundaries() {
    let mk_tx = |transform: [f32; 6]| SceneOp::NodeSetTextureXf {
        node_id: 1,
        slot_id: 1,
        transform,
        w: 64.0,
        h: 64.0,
        uv_rect: [0.0, 0.0, 1.0, 1.0],
        opacity: 1.0,
        clip: None,
    };
    let base = mk_tx([1.0 / 64.0, 0.0, 0.0, 1.0 / 64.0, 0.0, 0.0]); // exact det = 1/4096
    assert_eq!(SceneOp::decode(&base.encode().unwrap()).unwrap(), base);

    let rot90 = mk_tx([0.0, 1.0, -1.0, 0.0, 10.0, 20.0]); // |det| = 1.0
    assert_eq!(SceneOp::decode(&rot90.encode().unwrap()).unwrap(), rot90);

    // Reject singular, near-singular (< 1/4096), and > MAX_LINEAR_TRANSFORM (64.0).
    for bad_t in [
        [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        [1.0 / 65.0, 0.0, 0.0, 1.0 / 65.0, 0.0, 0.0],
        [MAX_LINEAR_TRANSFORM + 0.01, 0.0, 0.0, 1.0, 0.0, 0.0],
    ] {
        assert!(mk_tx(bad_t).validate().is_err());
    }
}

#[test]
fn t2_fa8_02_texture_xf_uv_rect_and_size_boundaries() {
    let mk_tx = |w: f32, h: f32, uv_rect: [f32; 4]| SceneOp::NodeSetTextureXf {
        node_id: 1,
        slot_id: 1,
        transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        w,
        h,
        uv_rect,
        opacity: 1.0,
        clip: None,
    };
    let ok_full = mk_tx(MAX_SCENE_COORD, 1.0, [0.0, 0.0, 1.0, 1.0]);
    let mut b = ok_full.encode().unwrap();
    assert_eq!(b.len(), 79);
    assert_eq!(SceneOp::decode(&b).unwrap(), ok_full);
    b.push(0);
    assert!(SceneOp::decode(&b).is_err());

    let ok_degen_uv = mk_tx(MAX_SCENE_COORD, 1.0, [0.5, 0.5, 0.5, 0.5]);
    assert!(ok_degen_uv.validate().is_ok());

    for bad in [
        mk_tx(10.0, 10.0, [-0.01, 0.0, 1.0, 1.0]),
        mk_tx(10.0, 10.0, [0.0, 0.0, 1.01, 1.0]),
        mk_tx(10.0, 10.0, [0.6, 0.0, 0.4, 1.0]),
        mk_tx(10.0, 10.0, [0.0, 0.7, 1.0, 0.2]),
        mk_tx(0.0, 10.0, [0.0, 0.0, 1.0, 1.0]),
        mk_tx(10.0, -1.0, [0.0, 0.0, 1.0, 1.0]),
        mk_tx(10.0, MAX_SCENE_COORD + 0.5, [0.0, 0.0, 1.0, 1.0]),
        mk_tx(f32::NAN, 10.0, [0.0, 0.0, 1.0, 1.0]),
    ] {
        assert!(bad.validate().is_err());
    }
}

#[test]
fn t2_fa8_03_clipped_partial_texture_xf_and_empty_clip_rect() {
    let (mock, mut bridge) = spawn_bridge("t2-fa8-03", MockFrescodConfig::default()).unwrap();
    let mut out = Vec::new();
    let (blob, slot_op) = make_solid_slot_blob(1, 16, 16, [0x22, 0x28, 0x2E, 0xFF]);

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
            // Partially off-screen child with clamped clip and normalized uv_rect in [0, 1].
            SceneOp::NodeSetTextureXf {
                node_id: 1,
                slot_id: 1,
                transform: [1.0, 0.0, 0.0, 1.0, 280.0, 200.0],
                w: 80.0,
                h: 80.0,
                uv_rect: [0.5, 0.5, 1.0, 1.0],
                opacity: 1.0,
                clip: Some([0.0, 0.0, 320.0, 240.0]),
            },
            // Hidden/fully clipped child with empty half-open clip [0,0,0,0).
            SceneOp::NodeSetTextureXf {
                node_id: 2,
                slot_id: 1,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                w: 16.0,
                h: 16.0,
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                opacity: 0.0,
                clip: Some([0.0, 0.0, 0.0, 0.0]),
            },
        ],
        &mut out,
    )
    .expect("clipped TEXTURE_XF frame must succeed");

    let ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert!(ops.iter().any(|o| matches!(
        &o.decoded,
        DecodedFrescoOp::SceneNodeTextureXf { params, .. }
        if (params.w - 80.0).abs() < 1e-4 && params.clip == Some([0.0, 0.0, 320.0, 240.0])
    )));
    assert!(ops.iter().any(|o| matches!(
        &o.decoded,
        DecodedFrescoOp::SceneNodeTextureXf { params, .. }
        if (params.w - 16.0).abs() < 1e-4 && params.clip == Some([0.0, 0.0, 0.0, 0.0])
    )));
}

#[test]
fn t2_fa8_04_unbound_and_cleared_slot_id_in_texture_xf_rejected() {
    let (_mock, mut bridge) = spawn_bridge("t2-fa8-04", MockFrescodConfig::default()).unwrap();
    let mut out = Vec::new();

    // Never-bound slot_id = 777.
    let res1 = send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        320,
        240,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetTextureXf {
            node_id: 1,
            slot_id: 777,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            w: 32.0,
            h: 32.0,
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            opacity: 1.0,
            clip: None,
        }],
        &mut out,
    );
    assert!(res1.is_err(), "unbound slot_id=777 must be rejected");

    // Bind slot 1, then SLOT_CLEAR slot 1, then reference slot 1 in TEXTURE_XF.
    let (blob, slot_op) = make_solid_slot_blob(1, 8, 8, [0xFF; 4]);
    send_frame_step(
        &mut bridge,
        1,
        1,
        2,
        320,
        240,
        FEATURE_SCENE_V2,
        &[blob],
        &[slot_op, SceneOp::SlotClear { slot_id: 1 }],
        &mut out,
    )
    .expect("bind + clear slot 1 must succeed");

    let res2 = send_frame_step(
        &mut bridge,
        1,
        1,
        3,
        320,
        240,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetTextureXf {
            node_id: 2,
            slot_id: 1,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            w: 32.0,
            h: 32.0,
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            opacity: 1.0,
            clip: None,
        }],
        &mut out,
    );
    assert!(res2.is_err(), "cleared slot_id=1 must be rejected");
}

#[test]
fn t2_fa8_05_interleaved_hybrid_z_stack_reordering_via_node_place() {
    let (mock, mut bridge) = spawn_bridge("t2-fa8-05", MockFrescodConfig::default()).unwrap();
    let mut out = Vec::new();
    let (blob, slot_op) = make_solid_slot_blob(1, 16, 16, [0xCC, 0xCC, 0xCC, 0xFF]);

    // Frame 1: Vector(10) -> Custom(11) -> Vector(12) -> Custom(13).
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
            SceneOp::NodeSetGroup {
                node_id: 1,
                parent: None,
                order: 0,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                clip: None,
                opacity: 1.0,
                flags: 0,
            },
            SceneOp::NodeSetRectRounded {
                node_id: 10,
                z: 0,
                x: 0.0,
                y: 0.0,
                w: 80.0,
                h: 32.0,
                radius: radius::SM,
                rgba: token("bg_elevated").light_srgb,
            },
            SceneOp::NodePlace { node_id: 10, parent: Some(1), order: 0 },
            SceneOp::NodeSetTextureXf {
                node_id: 11,
                slot_id: 1,
                transform: [1.0, 0.0, 0.0, 1.0, 20.0, 10.0],
                w: 80.0,
                h: 32.0,
                uv_rect: [0.0, 0.0, 0.5, 1.0],
                opacity: 1.0,
                clip: None,
            },
            SceneOp::NodePlace { node_id: 11, parent: Some(1), order: 1 },
            SceneOp::NodeSetRectRounded {
                node_id: 12,
                z: 2,
                x: 40.0,
                y: 20.0,
                w: 80.0,
                h: 32.0,
                radius: radius::SM,
                rgba: token("accent_fill").light_srgb,
            },
            SceneOp::NodePlace { node_id: 12, parent: Some(1), order: 2 },
            SceneOp::NodeSetTextureXf {
                node_id: 13,
                slot_id: 1,
                transform: [1.0, 0.0, 0.0, 1.0, 60.0, 30.0],
                w: 80.0,
                h: 32.0,
                uv_rect: [0.5, 0.0, 1.0, 1.0],
                opacity: 1.0,
                clip: None,
            },
            SceneOp::NodePlace { node_id: 13, parent: Some(1), order: 3 },
        ],
        &mut out,
    )
    .expect("4-layer hybrid stack must succeed");

    let frame1 = mock.wait_for_frame_end(1, Duration::from_secs(1));
    let root_gid = frame1
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeGroup { node_id, .. } => Some(*node_id),
            _ => None,
        })
        .expect("missing root group");
    let node10_fresco = frame1
        .iter()
        .find_map(|o| match &o.decoded {
            DecodedFrescoOp::SceneNodeRect { node_id, params } if params.x == 0.0 => Some(*node_id),
            _ => None,
        })
        .expect("missing node 10 rect");
    // Frame 2: Re-order node 10 above node 13 via NODE_PLACE (simulating SetWindowPos).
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
        &[SceneOp::NodePlace {
            node_id: 10,
            parent: Some(1),
            order: 4,
        }],
        &mut out,
    )
    .expect("Z re-order via NODE_PLACE must succeed");

    let ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert!(ops.iter().any(|o| matches!(
        &o.decoded,
        DecodedFrescoOp::SceneNodePlace { node_id, params }
        if *node_id == node10_fresco && params.parent == Some(root_gid) && params.order == 4
    )));
}

// ============================================================================
// FA9 Boundaries (5 tests)
// ============================================================================

#[test]
fn t2_fa9_01_truncated_header_and_oversized_record_lengths() {
    // len == 0 rejected.
    let mut c0 = Cursor::new(0u32.to_le_bytes().to_vec());
    assert!(matches!(
        peregrinus_wire::read_record(&mut c0),
        Err(WireError::RecordLength(0))
    ));

    // len == MAX_RECORD_BYTES + 1 rejected.
    let mut c_big = Cursor::new(((MAX_RECORD_BYTES as u32) + 1).to_le_bytes().to_vec());
    assert!(matches!(
        peregrinus_wire::read_record(&mut c_big),
        Err(WireError::RecordLength(_))
    ));

    // Partial 1..3 byte header buffered safely in RecordDecoder without panic.
    let mut dec = RecordDecoder::new();
    assert!(dec.push(&[5, 0]).unwrap().is_empty());
    assert_eq!(dec.buffered_len(), 2);

    // Truncated stream mid-header returns UnexpectedEof/Io or Truncated.
    let mut c_trunc = Cursor::new(vec![10u8, 0, 0, 0, tag::FONT_CLOSE, 1]);
    assert!(peregrinus_wire::read_record(&mut c_trunc).is_err());
}

#[test]
fn t2_fa9_02_trailing_1_byte_smuggling_across_all_19_v2_types() {
    // All 7 v2 scene ops (0x0014..=0x001A).
    let scene_ops = vec![
        SceneOp::NodeSetRectRounded {
            node_id: 1, z: 0, x: 0.0, y: 0.0, w: 10.0, h: 10.0, radius: 4.0, rgba: [0; 4],
        },
        SceneOp::NodeSetGroup {
            node_id: 2, parent: None, order: 0, transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            clip: None, opacity: 1.0, flags: 0,
        },
        SceneOp::NodePlace { node_id: 1, parent: Some(2), order: 0 },
        SceneOp::NodeSetFill {
            node_id: 3, rule: 0, transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], opacity: 1.0,
            clip: None, paint: FillPaint::Solid { rgba: [0; 4] }, verbs: vec![], points: vec![],
        },
        SceneOp::NodeSetFillTransform {
            node_id: 3, transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], opacity: 1.0, clip: None,
        },
        SceneOp::NodeSetTextureXf {
            node_id: 4, slot_id: 1, transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            w: 10.0, h: 10.0, uv_rect: [0.0, 0.0, 1.0, 1.0], opacity: 1.0, clip: None,
        },
        SceneOp::NodeSetTextRun {
            node_id: 5, font_id: 1, size_px: 14.0, weight: 400, x: 0.0, y: 0.0,
            rgba: [0; 4], text: "hi".into(),
        },
    ];
    assert_eq!(scene_ops.len(), 7);
    for (idx, sop) in scene_ops.iter().enumerate() {
        let mut bytes = sop.encode().unwrap();
        assert!(SceneOp::decode(&bytes).is_ok());
        bytes.push(0x00);
        assert!(
            SceneOp::decode(&bytes).is_err(),
            "v2 scene op #{idx} failed to reject 1 trailing byte"
        );
    }

    // All 7 v2 guest tags (16..=22).
    let guest_msgs = vec![
        GuestMessage::FontOpen(FontOpen { req_id: 1, name: "sans".into() }),
        GuestMessage::FontClose { font_id: 1 },
        GuestMessage::TextMeasure(TextMeasure {
            req_id: 1, font_id: 1, size_px: 14.0, weight: 400, text: "a".into(),
        }),
        GuestMessage::PopupOpen(PopupOpen {
            popup_id: 1, parent_window: 1, anchor: [0.0; 4], side: 0, align: 0,
            width: 10, height: 10, grab: false,
        }),
        GuestMessage::PopupPlace(PopupPlace {
            popup_id: 1, anchor: [0.0; 4], side: 0, align: 0, width: 10, height: 10,
        }),
        GuestMessage::PopupClose { popup_id: 1 },
        GuestMessage::AppMenu(AppMenuMessage {
            window: 1, app_name: "a".into(), sections: vec![],
        }),
    ];
    assert_eq!(guest_msgs.len(), 7);
    for (idx, gm) in guest_msgs.iter().enumerate() {
        let mut rec = gm.to_record().unwrap();
        assert!(GuestMessage::decode_record(rec.clone()).is_ok());
        rec.body.push(0x00);
        assert!(
            GuestMessage::decode_record(rec).is_err(),
            "v2 guest tag #{idx} failed to reject 1 trailing byte"
        );
    }

    // All 5 v2 host tags (0x84..=0x88).
    let host_msgs = vec![
        HostMessage::Appearance(Appearance {
            scheme: 0, high_contrast: false, accent: 0, text_size_milli: 1000, host_features: 0,
        }),
        HostMessage::FontReply(FontReply {
            req_id: 1, font_id: 1, units_per_em: 1000, ascent_units: 780,
            descent_units: -220, mono_advance_units: 0,
        }),
        HostMessage::TextMeasureReply(TextMeasureReply {
            req_id: 1, width_px: 10.0, ascent_px: 8.0, descent_px: -2.0,
        }),
        HostMessage::PopupEvent(PopupEvent::Placed {
            popup_id: 1, x: 0.0, y: 0.0, width: 10.0, height: 10.0, side: 0,
        }),
        HostMessage::AppMenuPicked(AppMenuPicked { window: 1, menu: 0, index: 0 }),
    ];
    assert_eq!(host_msgs.len(), 5);
    for (idx, hm) in host_msgs.iter().enumerate() {
        let mut rec = hm.to_record().unwrap();
        assert!(HostMessage::decode_record(rec.clone()).is_ok());
        rec.body.push(0x00);
        assert!(
            HostMessage::decode_record(rec).is_err(),
            "v2 host tag #{idx} failed to reject 1 trailing byte"
        );
    }
    assert_eq!(scene_ops.len() + guest_msgs.len() + host_msgs.len(), 19);
}

#[test]
fn t2_fa9_03_input_event_bounds_and_unknown_kind_rejection() {
    assert!(InputEvent::Motion { window: 1, x: f32::NAN, y: 0.0 }.validate().is_err());
    assert!(InputEvent::Scroll { window: 1, dx: 0.0, dy: f32::INFINITY }.validate().is_err());
    assert!(InputEvent::Resize {
        window: 1,
        width: MAX_SURFACE_DIM + 1,
        height: 100,
    }
    .validate()
    .is_err());
    assert!(InputEvent::Pad {
        window: 1,
        pad: PadState {
            index: MAX_PADS,
            ..PadState::default()
        },
    }
    .validate()
    .is_err());

    // Invalid booleans and unknown input kinds (0, 9, 255).
    assert!(InputEvent::decode(&[1, 1, 0, 0, 0, 0x04, 0, 2, 0]).is_err()); // Key pressed=2
    assert!(InputEvent::decode(&[3, 1, 0, 0, 0, 1, 2]).is_err());          // Button pressed=2
    for unknown_kind in [0u8, 9u8, 255u8] {
        assert!(InputEvent::decode(&[unknown_kind, 1, 0, 0, 0, 0]).is_err());
    }
}

#[test]
fn t2_fa9_04_unadvertised_app_menu_without_forum_menu_handled_cleanly() {
    let (_mock, mut bridge) = spawn_bridge("t2-fa9-04", MockFrescodConfig::default()).unwrap();
    assert!(!bridge.has_forum_menu());
    let mem = SliceGuestMemory { bytes: Vec::new() };
    let mut out = Vec::new();

    // Guest sends TAG_APP_MENU even though FEATURE_APP_MENU was NOT advertised.
    // Bridge must handle cleanly (ignore/deny without panic or corrupting window state).
    let _ = bridge.handle_guest_message(
        GuestMessage::AppMenu(AppMenuMessage {
            window: 1,
            app_name: "Hostile".into(),
            sections: vec![AppMenuSection {
                title: "File".into(),
                items: vec![AppMenuItem::Action {
                    label: "Open".into(),
                    enabled: true,
                }],
            }],
        }),
        &mem,
        Some(&mut out),
        Instant::now(),
    );

    // Subsequent valid v2 frame on the same bridge must still commit cleanly!
    out.clear();
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        320,
        240,
        FEATURE_SCENE_V2,
        &[],
        &[SceneOp::NodeSetRectRounded {
            node_id: 1,
            z: 0,
            x: 0.0,
            y: 0.0,
            w: 320.0,
            h: 240.0,
            radius: 0.0,
            rgba: token("bg_canvas").light_srgb,
        }],
        &mut out,
    )
    .expect("bridge must remain healthy after unadvertised TAG_APP_MENU");
    assert!(decode_host_messages(&out)
        .unwrap()
        .iter()
        .any(|m| matches!(m, HostMessage::Ack(Ack::Holds { version: 1, .. }))));
}

#[test]
fn t2_fa9_05_deterministic_5000_case_wire_byte_mutation_fuzzing() {
    // Deterministic Xorshift64* PRNG (zero external crate needed).
    struct Rng(u64);
    impl Rng {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn next_usize(&mut self, bound: usize) -> usize {
            if bound == 0 {
                0
            } else {
                (self.next_u64() as usize) % bound
            }
        }
        fn next_u8(&mut self) -> u8 {
            (self.next_u64() & 0xFF) as u8
        }
    }

    // Seed corpus covering all v2 guest tags, v2 host tags, and v2 scene ops.
    let guest_seeds: Vec<Record> = vec![
        GuestMessage::Begin(FrameBegin {
            window: 1, epoch: 1, base: 0, version: 1, width: 640, height: 480, features: 0x7F,
        }).to_record().unwrap(),
        GuestMessage::Op(SceneOp::NodeSetRectRounded {
            node_id: 1, z: 0, x: 1.0, y: 2.0, w: 30.0, h: 40.0, radius: 6.0, rgba: [1, 2, 3, 255],
        }.to_op_record().unwrap()).to_record().unwrap(),
        GuestMessage::Op(SceneOp::NodeSetGroup {
            node_id: 2, parent: Some(1), order: 0, transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            clip: Some([0.0, 0.0, 100.0, 100.0]), opacity: 1.0, flags: 1,
        }.to_op_record().unwrap()).to_record().unwrap(),
        GuestMessage::Op(SceneOp::NodeSetFill {
            node_id: 3, rule: 0, transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], opacity: 1.0,
            clip: None,
            paint: FillPaint::Linear {
                x0: 0.0, y0: 0.0, x1: 10.0, y1: 10.0,
                stops: vec![GradientStop { offset: 0.0, rgba: [0x80; 4] }],
            },
            verbs: vec![fill_verb::MOVE, fill_verb::LINE, fill_verb::CLOSE],
            points: vec![[0.0, 0.0], [10.0, 10.0]],
        }.to_op_record().unwrap()).to_record().unwrap(),
        GuestMessage::Op(SceneOp::NodeSetTextureXf {
            node_id: 4, slot_id: 1, transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            w: 16.0, h: 16.0, uv_rect: [0.0, 0.0, 1.0, 1.0], opacity: 1.0, clip: None,
        }.to_op_record().unwrap()).to_record().unwrap(),
        GuestMessage::Op(SceneOp::NodeSetTextRun {
            node_id: 5, font_id: 1, size_px: 14.0, weight: 400, x: 0.0, y: 0.0,
            rgba: [0x18, 0x1C, 0x20, 0xFF], text: "Fuzz".into(),
        }.to_op_record().unwrap()).to_record().unwrap(),
        GuestMessage::FontOpen(FontOpen { req_id: 1, name: "system-sans".into() }).to_record().unwrap(),
        GuestMessage::TextMeasure(TextMeasure {
            req_id: 2, font_id: 1, size_px: 15.0, weight: 500, text: "abc".into(),
        }).to_record().unwrap(),
        GuestMessage::PopupOpen(PopupOpen {
            popup_id: 1, parent_window: 1, anchor: [1.0, 2.0, 3.0, 4.0], side: 0, align: 0,
            width: 100, height: 80, grab: true,
        }).to_record().unwrap(),
        GuestMessage::AppMenu(AppMenuMessage {
            window: 1, app_name: "App".into(),
            sections: vec![AppMenuSection {
                title: "File".into(),
                items: vec![AppMenuItem::Action { label: "Open".into(), enabled: true }],
            }],
        }).to_record().unwrap(),
    ];

    let host_seeds: Vec<Record> = vec![
        HostMessage::Appearance(Appearance {
            scheme: 1, high_contrast: false, accent: 0, text_size_milli: 1000, host_features: 0x78,
        }).to_record().unwrap(),
        HostMessage::FontReply(FontReply {
            req_id: 1, font_id: 1, units_per_em: 1000, ascent_units: 780,
            descent_units: -220, mono_advance_units: 0,
        }).to_record().unwrap(),
        HostMessage::TextMeasureReply(TextMeasureReply {
            req_id: 1, width_px: 42.0, ascent_px: 10.0, descent_px: -3.0,
        }).to_record().unwrap(),
        HostMessage::PopupEvent(PopupEvent::Placed {
            popup_id: 1, x: 1.0, y: 2.0, width: 100.0, height: 80.0, side: 1,
        }).to_record().unwrap(),
        HostMessage::AppMenuPicked(AppMenuPicked { window: 1, menu: 0, index: 1 }).to_record().unwrap(),
        HostMessage::Input(InputEvent::Focus { window: 1, focused: true, cause: 2 }).to_record().unwrap(),
    ];

    let mut rng = Rng(0xA71A_5EED_CAFE_BABE);
    let mut total_cases = 0usize;
    let mut guest_ok = 0usize;
    let mut host_ok = 0usize;

    // 3,000 guest record mutations + 2,500 host record mutations = 5,500 deterministic cases.
    for _ in 0..3_000 {
        let seed = &guest_seeds[rng.next_usize(guest_seeds.len())];
        let mut body = seed.body.clone();
        let mut tag_val = seed.tag;
        match rng.next_usize(5) {
            0 if !body.is_empty() => {
                let idx = rng.next_usize(body.len());
                body[idx] ^= 1u8 << (rng.next_usize(8));
            }
            1 => {
                let new_len = rng.next_usize(body.len().saturating_add(1));
                body.truncate(new_len);
            }
            2 => {
                let extra = 1 + rng.next_usize(8);
                for _ in 0..extra {
                    body.push(rng.next_u8());
                }
            }
            3 => {
                tag_val = rng.next_u8();
            }
            _ => {
                let len = rng.next_usize(96);
                body = (0..len).map(|_| rng.next_u8()).collect();
            }
        }
        if let Ok(rec) = Record::new(tag_val, body) {
            if let Ok(gm) = GuestMessage::decode_record(rec) {
                // If it decoded as GuestMessage::Op, also decode inner SceneOp safely.
                if let GuestMessage::Op(op_rec) = gm {
                    let _ = op_rec.decode_scene_op();
                }
                guest_ok += 1;
            }
        }
        total_cases += 1;
    }

    for _ in 0..2_500 {
        let seed = &host_seeds[rng.next_usize(host_seeds.len())];
        let mut body = seed.body.clone();
        let mut tag_val = seed.tag;
        match rng.next_usize(5) {
            0 if !body.is_empty() => {
                let idx = rng.next_usize(body.len());
                body[idx] ^= 1u8 << (rng.next_usize(8));
            }
            1 => {
                let new_len = rng.next_usize(body.len().saturating_add(1));
                body.truncate(new_len);
            }
            2 => {
                let extra = 1 + rng.next_usize(8);
                for _ in 0..extra {
                    body.push(rng.next_u8());
                }
            }
            3 => {
                tag_val = rng.next_u8();
            }
            _ => {
                let len = rng.next_usize(64);
                body = (0..len).map(|_| rng.next_u8()).collect();
            }
        }
        if let Ok(rec) = Record::new(tag_val, body) {
            if HostMessage::decode_record(rec).is_ok() {
                host_ok += 1;
            }
        }
        total_cases += 1;
    }

    assert!(total_cases >= 5_000, "must execute >= 5,000 fuzz cases");
    assert!(
        guest_ok < 3_000 && host_ok < 2_500,
        "fuzz mutations must exercise rejection paths too (guest_ok={guest_ok}, host_ok={host_ok})"
    );
}

// ============================================================================
// FA11 Boundaries — R8, SLOT_UPDATE_REGION, GLYPH_RUN & TEXTURE_PERSP (6 tests)
// ============================================================================

#[test]
fn t2_fa11_01_r8_shm_rejection_max_band_and_slot_update_region_boundaries() {
    // 1. ShmSurfaceDesc rejects PixelFormat::R8 in both validate() and raw decode().
    let r8_shm = ShmSurfaceDesc {
        slot_id: 1,
        width: 16,
        height: 16,
        stride: 16,
        format: PixelFormat::R8,
        dmg_x: 0,
        dmg_y: 0,
        dmg_w: 16,
        dmg_h: 16,
        segments: vec![GuestSgSeg { gpa: 0, len: 256 }],
    };
    assert!(matches!(
        r8_shm.validate(),
        Err(WireError::InvalidField("unsupported ShmSurface pixel format"))
    ));

    // Hand-craft raw 40-byte SHM_SURFACE header with format byte = 5 (R8) + 3 pad bytes
    // and verify decode rejects R8 pre-alloc before inspecting hostile nseg = u32::MAX.
    let mut raw_shm = Vec::with_capacity(40);
    raw_shm.extend_from_slice(&1u32.to_le_bytes()); // slot_id
    raw_shm.extend_from_slice(&16u32.to_le_bytes()); // width
    raw_shm.extend_from_slice(&16u32.to_le_bytes()); // height
    raw_shm.extend_from_slice(&16u32.to_le_bytes()); // stride
    raw_shm.push(5u8); // PixelFormat::R8
    raw_shm.extend_from_slice(&[0u8; 3]); // 3-byte pad to offset 20
    raw_shm.extend_from_slice(&0u32.to_le_bytes()); // dmg_x
    raw_shm.extend_from_slice(&0u32.to_le_bytes()); // dmg_y
    raw_shm.extend_from_slice(&16u32.to_le_bytes()); // dmg_w
    raw_shm.extend_from_slice(&16u32.to_le_bytes()); // dmg_h
    raw_shm.extend_from_slice(&u32::MAX.to_le_bytes()); // hostile seg_count
    assert_eq!(raw_shm.len(), 40);
    assert!(matches!(
        ShmSurfaceDesc::decode(&raw_shm),
        Err(WireError::InvalidField("unsupported ShmSurface pixel format"))
    ));

    // 2. convert_to_rgba8 rejects PixelFormat::R8.
    let conv_err = convert_to_rgba8(&[0x55; 16], 4, 4, 4, PixelFormat::R8).unwrap_err();
    assert!(matches!(conv_err, BridgeError::Invalid(_)));

    // 3. Exact MAX_BAND_BYTES (4096 x 4095 = 16_773_120 B) succeeds vs 4006 x 4187 = 16_773_122 B rejected.
    assert_eq!(4096usize * 4095usize, MAX_BAND_BYTES);
    assert_eq!(4006usize * 4187usize, MAX_BAND_BYTES + 2);
    let (mock, mut bridge) = spawn_bridge("t2-fa11-01", MockFrescodConfig::default()).unwrap();
    let mut out = Vec::new();

    // First verify over-band (MAX_BAND_BYTES + 2) is rejected cleanly with 0 budget leak.
    let (over_blob, over_op) = make_r8_atlas_blob(1, 4006, 4187, 0x33);
    let over_err = send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        1024,
        768,
        FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN,
        &[over_blob],
        &[over_op],
        &mut out,
    )
    .unwrap_err();
    assert!(
        matches!(over_err, BridgeError::Invalid("R8 atlas exceeds MAX_BAND_BYTES")),
        "expected R8 MAX_BAND_BYTES rejection, got {over_err:?}"
    );
    assert!(!bridge.has_active_frame());
    assert_eq!(bridge.texture_used_bytes(), 0);
    let over_leak = mock.snapshot_ops();
    assert!(
        !over_leak.iter().any(|o| matches!(
            o.decoded,
            DecodedFrescoOp::WindowPresent(_)
                | DecodedFrescoOp::WindowPresentDamage(_)
                | DecodedFrescoOp::SlotSet(_)
        )),
        "over-band R8 upload must not leak SlotSet or presentation ops"
    );

    // Exact MAX_BAND_BYTES R8 SlotSetBlob + full SlotUpdateRegion succeeds.
    out.clear();
    mock.clear_ops();
    let (exact_blob, exact_op) = make_r8_atlas_blob(2, 4096, 4095, 0x7F);
    send_frame_step(
        &mut bridge,
        1,
        1,
        2,
        1024,
        768,
        FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN,
        &[exact_blob],
        &[
            exact_op,
            make_r8_slot_update_region(2, 0, 0, 4096, 4095, vec![0x88; MAX_BAND_BYTES]),
        ],
        &mut out,
    )
    .expect("exact MAX_BAND_BYTES R8 SlotSetBlob + SlotUpdateRegion must succeed");
    let ops = mock.wait_until(Duration::from_secs(2), |ops| {
        ops.iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::WindowPresent(_)))
    });
    assert!(
        ops.iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::WindowPresent(_))),
        "expected WindowPresent for exact MAX_BAND_BYTES R8 frame"
    );
    let r8_sets = find_slot_sets(&ops, Some(TextureFormat::R8Unorm));
    assert_eq!(r8_sets.len(), 1, "expected exactly 1 R8Unorm SlotSet");
    let (fwin, ref r8_set) = r8_sets[0];
    let SlotKind::Texture(r8_desc) = r8_set.kind;
    assert_eq!((r8_desc.width, r8_desc.height), (4096, 4095));
    let r8_fslot = r8_set.slot_id;
    let tracked = mock
        .bound_slot(fwin, r8_fslot)
        .expect("exact MAX_BAND_BYTES R8 slot must be tracked on MockFrescod");
    assert_eq!(tracked.blob_len, Some(MAX_BAND_BYTES));
    assert_eq!(tracked.update_count, 1);
    let r8_updates = find_slot_updates(&ops, Some(r8_fslot));
    assert_eq!(r8_updates.len(), 1, "expected 1 SlotUpdateRegion for R8 slot");
    let (upd_win, ref upd) = r8_updates[0];
    assert_eq!(upd_win, fwin);
    assert_eq!(
        (upd.dst_x, upd.dst_y, upd.width, upd.height),
        (0, 0, 4096, 4095)
    );
    assert_eq!(upd.bytes.len(), MAX_BAND_BYTES);
    assert_eq!(bridge.texture_used_bytes(), MAX_BAND_BYTES as u64);

    // 4. Wire SlotUpdateRegion boundary checks (header-only pre-alloc RecordLength, Overflow, dim bounds).
    let build_hdr = |x: u32, y: u32, w: u32, h: u32, fmt: u8, plen: u32| -> Vec<u8> {
        let mut b = Vec::with_capacity(27);
        b.extend_from_slice(&op::SLOT_UPDATE_REGION.to_le_bytes());
        b.extend_from_slice(&2u32.to_le_bytes()); // slot_id
        b.extend_from_slice(&x.to_le_bytes());
        b.extend_from_slice(&y.to_le_bytes());
        b.extend_from_slice(&w.to_le_bytes());
        b.extend_from_slice(&h.to_le_bytes());
        b.push(fmt);
        b.extend_from_slice(&plen.to_le_bytes());
        b
    };

    // 3289 * 5101 = 16_777_189 B (exact +1 over MAX_RECORD_BYTES - 28 = 16_777_188).
    let r8_over_wire = build_hdr(0, 0, 3289, 5101, PixelFormat::R8 as u8, 16_777_189);
    assert!(matches!(
        SceneOp::decode(&r8_over_wire),
        Err(WireError::RecordLength(16_777_217))
    ));

    // 773 * 5426 * 4 = 16_777_192 B (RGBA8 +4 over MAX_RECORD_BYTES - 28).
    let rgba_over_wire = build_hdr(0, 0, 773, 5426, PixelFormat::Rgba8 as u8, 16_777_192);
    assert!(matches!(
        SceneOp::decode(&rgba_over_wire),
        Err(WireError::RecordLength(16_777_220))
    ));

    // x + w and y + h u32 overflow.
    assert!(matches!(
        SceneOp::decode(&build_hdr(u32::MAX, 0, 1, 1, PixelFormat::R8 as u8, 1)),
        Err(WireError::Overflow(_))
    ));
    assert!(matches!(
        SceneOp::decode(&build_hdr(0, u32::MAX, 1, 1, PixelFormat::R8 as u8, 1)),
        Err(WireError::Overflow(_))
    ));

    // Dimension bounds: 0 and MAX_SURFACE_DIM + 1 (8193).
    for (w, h) in [(0, 1), (1, 0), (MAX_SURFACE_DIM + 1, 1), (1, MAX_SURFACE_DIM + 1)] {
        assert!(
            matches!(
                SceneOp::decode(&build_hdr(0, 0, w, h, 5, 0)),
                Err(WireError::InvalidField(_))
            ),
            "expected InvalidField for region dims ({w}, {h})"
        );
    }
}

#[test]
fn t2_fa11_02_r8_slot_format_mismatch_and_textured_node_rejections() {
    let (mock, mut bridge) = spawn_bridge("t2-fa11-02", MockFrescodConfig::default()).unwrap();
    let (r8_blob, r8_op) = make_r8_atlas_blob(1, 64, 64, 0xCC);
    let (rgba_blob, rgba_op) = make_solid_slot_blob(2, 64, 64, [0x20, 0x40, 0x60, 0xFF]);
    let mut out = Vec::new();
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        320,
        240,
        FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN | FEATURE_TEXTURE_PERSP,
        &[r8_blob, rgba_blob],
        &[r8_op, rgba_op],
        &mut out,
    )
    .expect("bind R8 slot 1 and RGBA8 slot 2");
    let init_ops = mock.wait_until(Duration::from_secs(1), |ops| {
        ops.iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::WindowPresent(_)))
    });
    assert!(
        init_ops
            .iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::WindowPresent(_))),
        "initial bind frame must emit WindowPresent"
    );
    assert_eq!(
        find_slot_sets(&init_ops, Some(TextureFormat::R8Unorm)).len(),
        1
    );
    assert_eq!(
        find_slot_sets(&init_ops, Some(TextureFormat::Rgba8UnormSrgb)).len(),
        1
    );
    let expected_budget = (64 * 64) + (64 * 64 * 4);
    assert_eq!(bridge.texture_used_bytes(), expected_budget as u64);

    let rejected_ops: [(&str, SceneOp); 8] = [
        (
            "SlotUpdateRegion(Rgba8) on R8 slot",
            make_rgba8_slot_update_region(1, 0, 0, 4, 4, vec![0xFF; 64]),
        ),
        (
            "SlotUpdateRegion(R8) on RGBA8 slot",
            make_r8_slot_update_region(2, 0, 0, 4, 4, vec![0xFF; 16]),
        ),
        (
            "SlotUpdateRegion(R8) OOB x+w",
            make_r8_slot_update_region(1, 60, 0, 5, 4, vec![0xFF; 20]),
        ),
        (
            "SlotUpdateRegion(R8) OOB y+h",
            make_r8_slot_update_region(1, 0, 60, 4, 5, vec![0xFF; 20]),
        ),
        (
            "SlotUpdateRegion(R8) unbound slot",
            make_r8_slot_update_region(999, 0, 0, 4, 4, vec![0xFF; 16]),
        ),
        (
            "NodeSetSurface targeting R8 slot",
            SceneOp::NodeSetSurface {
                node_id: 10,
                slot_id: 1,
                z: 0,
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
        ),
        (
            "NodeSetTextureXf targeting R8 slot",
            SceneOp::NodeSetTextureXf {
                node_id: 11,
                slot_id: 1,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                w: 64.0,
                h: 64.0,
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                opacity: 1.0,
                clip: None,
            },
        ),
        (
            "NodeSetTexturePersp targeting R8 slot",
            make_texture_persp_op(
                12,
                1,
                persp_rect_homography(0.0, 0.0, 64.0, 64.0),
                [0.0, 0.0, 1.0, 1.0],
                1.0,
                None,
            ),
        ),
    ];

    for (idx, (label, op)) in rejected_ops.into_iter().enumerate() {
        out.clear();
        mock.clear_ops();
        let err = send_frame_step(
            &mut bridge,
            1,
            1,
            2 + idx as u64,
            320,
            240,
            FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN | FEATURE_TEXTURE_PERSP,
            &[],
            &[op],
            &mut out,
        )
        .unwrap_err();
        assert!(
            matches!(err, BridgeError::Invalid(_)),
            "{label}: expected BridgeError::Invalid, got {err:?}"
        );
        assert!(!bridge.has_active_frame(), "{label}: must abort active frame");
        assert!(out.is_empty(), "{label}: must not emit Ack");
        assert_eq!(
            bridge.texture_used_bytes(),
            expected_budget as u64,
            "{label}: budget must remain unchanged"
        );
        let leak_ops = mock.snapshot_ops();
        assert!(
            !leak_ops.iter().any(|o| matches!(
                o.decoded,
                DecodedFrescoOp::WindowPresent(_)
                    | DecodedFrescoOp::WindowPresentDamage(_)
                    | DecodedFrescoOp::SceneNodeTexturePersp { .. }
                    | DecodedFrescoOp::SceneNodeTextureXf { .. }
                    | DecodedFrescoOp::SceneNodeTexture { .. }
                    | DecodedFrescoOp::SlotUpdateRegion(_)
                    | DecodedFrescoOp::SlotSet(_)
            )),
            "{label}: rejected frame must not leak presentation, slot, or texture ops to MockFrescod, got {leak_ops:?}"
        );
    }

    // R8 SlotSetBlob with mismatched blob byte length (short w*h - 1 and oversized w*h * 4).
    for (mismatch_idx, (label, bad_len)) in [
        ("R8 SlotSetBlob short blob (w*h - 1)", 64 * 64 - 1),
        ("R8 SlotSetBlob oversized RGBA-sized blob (w*h * 4)", 64 * 64 * 4),
    ]
    .into_iter()
    .enumerate()
    {
        out.clear();
        mock.clear_ops();
        let (bad_blob, bad_op) = make_r8_atlas_blob_bytes(3, 64, 64, vec![0xAA; bad_len]);
        let err = send_frame_step(
            &mut bridge,
            1,
            1,
            20 + mismatch_idx as u64,
            320,
            240,
            FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN | FEATURE_TEXTURE_PERSP,
            &[bad_blob],
            &[bad_op],
            &mut out,
        )
        .unwrap_err();
        assert!(
            matches!(err, BridgeError::Invalid(_)),
            "{label}: expected BridgeError::Invalid, got {err:?}"
        );
        assert!(!bridge.has_active_frame(), "{label}: must abort active frame");
        assert!(out.is_empty(), "{label}: must not emit Ack");
        assert_eq!(
            bridge.texture_used_bytes(),
            expected_budget as u64,
            "{label}: budget must remain unchanged"
        );
        let leak_ops = mock.snapshot_ops();
        assert!(
            !leak_ops.iter().any(|o| matches!(
                o.decoded,
                DecodedFrescoOp::WindowPresent(_)
                    | DecodedFrescoOp::WindowPresentDamage(_)
                    | DecodedFrescoOp::SceneNodeTexturePersp { .. }
                    | DecodedFrescoOp::SceneNodeTextureXf { .. }
                    | DecodedFrescoOp::SceneNodeTexture { .. }
                    | DecodedFrescoOp::SlotUpdateRegion(_)
                    | DecodedFrescoOp::SlotSet(_)
            )),
            "{label}: rejected R8 blob-length-mismatch frame must not leak ops to MockFrescod, got {leak_ops:?}"
        );
    }
}

#[test]
fn t2_fa11_03_glyph_run_max_4096_vs_4097_color_half_dims_and_u32_overflow() {
    // 1. Exact MAX_GLYPH_RUN_GLYPHS (4096) accepted end-to-end (wire + bridge).
    assert_eq!(MAX_GLYPH_RUN_GLYPHS, 4096);
    let max_glyphs: Vec<_> = (0..MAX_GLYPH_RUN_GLYPHS)
        .map(|i| {
            let col = (i % 64) as u32;
            let row = (i / 64) as u32;
            make_mono_glyph(col as f32 * 4.0, row as f32 * 4.0, col * 2, row * 2, 2, 2, 0.0, 2.0)
        })
        .collect();
    let max_run = make_glyph_run_op(
        10,
        0.0,
        0.0,
        1,
        128,
        128,
        token("text_primary").light_srgb,
        max_glyphs.clone(),
    );
    let max_rec = max_run.to_op_record().expect("4096 glyphs must encode");
    assert_eq!(
        2 + max_rec.payload.len(),
        GLYPH_RUN_HEADER_LEN + MAX_GLYPH_RUN_GLYPHS * GLYPH_INSTANCE_LEN
    );
    assert_eq!(2 + max_rec.payload.len(), 131_106);
    assert_eq!(max_rec.decode_scene_op().unwrap(), max_run);

    let (mock, mut bridge) = spawn_bridge("t2-fa11-03", MockFrescodConfig::default()).unwrap();
    let (r8_blob, r8_op) = make_r8_atlas_blob(1, 128, 128, 0xFF);
    let mut out = Vec::new();
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        640,
        480,
        FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN,
        &[r8_blob],
        &[r8_op, max_run],
        &mut out,
    )
    .expect("4096-glyph run must succeed through FrescoBridge");
    let ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    let runs = find_glyph_runs(&ops);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].2.glyphs.len(), 4096);

    // 2. 4097 glyphs rejected by validate() and pre-alloc decode(); u32::MAX rejected pre-alloc.
    let mut over_glyphs = max_glyphs;
    over_glyphs.push(make_mono_glyph(0.0, 0.0, 0, 0, 2, 2, 0.0, 2.0));
    let over_run = make_glyph_run_op(
        11,
        0.0,
        0.0,
        1,
        128,
        128,
        token("text_primary").light_srgb,
        over_glyphs,
    );
    assert!(matches!(
        over_run.validate(),
        Err(WireError::InvalidField("glyph count exceeds MAX_GLYPH_RUN_GLYPHS"))
    ));

    let make_raw_hdr = |glyph_count: u32| -> Vec<u8> {
        let mut b = Vec::with_capacity(GLYPH_RUN_HEADER_LEN);
        b.extend_from_slice(&op::NODE_SET_GLYPH_RUN.to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes()); // node_id
        b.extend_from_slice(&0.0f32.to_le_bytes()); // x
        b.extend_from_slice(&0.0f32.to_le_bytes()); // y
        b.extend_from_slice(&1u32.to_le_bytes()); // atlas_slot_id
        b.extend_from_slice(&64u32.to_le_bytes()); // atlas_width
        b.extend_from_slice(&64u32.to_le_bytes()); // atlas_height
        b.extend_from_slice(&[0xFF; 4]); // rgba
        b.extend_from_slice(&glyph_count.to_le_bytes());
        b
    };
    assert!(matches!(
        SceneOp::decode(&make_raw_hdr(4097)),
        Err(WireError::InvalidField("glyph count exceeds MAX_GLYPH_RUN_GLYPHS"))
    ));
    assert!(matches!(
        SceneOp::decode(&make_raw_hdr(u32::MAX)),
        Err(WireError::InvalidField("glyph count exceeds MAX_GLYPH_RUN_GLYPHS"))
    ));

    // Truncated < 34 B and trailing +1 B rejected.
    let mut trunc = make_raw_hdr(0);
    trunc.pop();
    assert!(matches!(
        SceneOp::decode(&trunc),
        Err(WireError::Truncated {
            expected: 34,
            actual: 33
        })
    ));
    let mut extra = make_raw_hdr(0);
    extra.push(0xAA);
    assert!(matches!(
        SceneOp::decode(&extra),
        Err(WireError::LengthMismatch {
            expected: 34,
            actual: 35
        })
    ));

    // 3. u32 overflow on atlas_u + atlas_w and atlas_v + atlas_h.
    for g in [
        make_mono_glyph(0.0, 0.0, 0x7FFF_FFFF, 0, u32::MAX, 1, 0.0, 0.0),
        make_mono_glyph(0.0, 0.0, 1, 0, u32::MAX, 1, 0.0, 0.0),
        make_mono_glyph(0.0, 0.0, 0, 1, 1, u32::MAX, 0.0, 0.0),
    ] {
        let op = make_glyph_run_op(1, 0.0, 0.0, 1, 64, 64, [0xFF; 4], vec![g]);
        assert!(
            matches!(op.validate(), Err(WireError::Overflow(_))),
            "expected Overflow for glyph {g:?}"
        );
    }

    // 4. Mono OOB vs GLYPH_COLOR_FLAG half-dimensions (64x64 -> color 32x32; 1x1 -> color 0x0).
    let mono_oob_u = make_glyph_run_op(
        1,
        0.0,
        0.0,
        1,
        64,
        64,
        [0xFF; 4],
        vec![make_mono_glyph(0.0, 0.0, 60, 0, 5, 4, 0.0, 0.0)],
    );
    let mono_oob_v = make_glyph_run_op(
        1,
        0.0,
        0.0,
        1,
        64,
        64,
        [0xFF; 4],
        vec![make_mono_glyph(0.0, 0.0, 0, 60, 4, 5, 0.0, 0.0)],
    );
    assert!(matches!(mono_oob_u.validate(), Err(WireError::InvalidField(_))));
    assert!(matches!(mono_oob_v.validate(), Err(WireError::InvalidField(_))));

    let color_ok = make_glyph_run_op(
        1,
        0.0,
        0.0,
        1,
        64,
        64,
        [0xFF; 4],
        vec![make_color_emoji_glyph(0.0, 0.0, 16, 16, 16, 16, 0.0, 0.0)],
    );
    assert!(color_ok.validate().is_ok());

    let color_oob_u = make_glyph_run_op(
        1,
        0.0,
        0.0,
        1,
        64,
        64,
        [0xFF; 4],
        vec![make_color_emoji_glyph(0.0, 0.0, 17, 16, 16, 16, 0.0, 0.0)],
    );
    let color_oob_v = make_glyph_run_op(
        1,
        0.0,
        0.0,
        1,
        64,
        64,
        [0xFF; 4],
        vec![make_color_emoji_glyph(0.0, 0.0, 16, 17, 16, 16, 0.0, 0.0)],
    );
    assert!(matches!(color_oob_u.validate(), Err(WireError::InvalidField(_))));
    assert!(matches!(color_oob_v.validate(), Err(WireError::InvalidField(_))));

    // Odd 1x1 atlas -> color half-dims are 0x0, so w=1 is rejected while empty space (w=0,h=0) is accepted.
    assert!(make_glyph_run_op(
        1,
        0.0,
        0.0,
        1,
        1,
        1,
        [0xFF; 4],
        vec![make_color_emoji_glyph(0.0, 0.0, 0, 0, 0, 0, 0.0, 0.0)],
    )
    .validate()
    .is_ok());
    assert!(matches!(
        make_glyph_run_op(
            1,
            0.0,
            0.0,
            1,
            1,
            1,
            [0xFF; 4],
            vec![make_color_emoji_glyph(0.0, 0.0, 0, 0, 1, 0, 0.0, 0.0)],
        )
        .validate(),
        Err(WireError::InvalidField(_))
    ));

    // 5. Atlas dimension bounds (0, 8193) and non-finite / out-of-range coordinates.
    for (aw, ah) in [(0, 64), (64, 0), (MAX_SURFACE_DIM + 1, 64), (64, MAX_SURFACE_DIM + 1)] {
        assert!(matches!(
            make_glyph_run_op(1, 0.0, 0.0, 1, aw, ah, [0xFF; 4], vec![]).validate(),
            Err(WireError::InvalidField(_))
        ));
    }
    for bad_f in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, MAX_SCENE_COORD + 1.0, -(MAX_SCENE_COORD + 1.0)] {
        assert!(make_glyph_run_op(1, bad_f, 0.0, 1, 64, 64, [0xFF; 4], vec![]).validate().is_err());
        assert!(make_glyph_run_op(1, 0.0, bad_f, 1, 64, 64, [0xFF; 4], vec![]).validate().is_err());
        assert!(make_glyph_run_op(
            1,
            0.0,
            0.0,
            1,
            64,
            64,
            [0xFF; 4],
            vec![make_mono_glyph(bad_f, 0.0, 0, 0, 4, 4, 0.0, 0.0)],
        )
        .validate()
        .is_err());
        assert!(make_glyph_run_op(
            1,
            0.0,
            0.0,
            1,
            64,
            64,
            [0xFF; 4],
            vec![make_mono_glyph(0.0, bad_f, 0, 0, 4, 4, 0.0, 0.0)],
        )
        .validate()
        .is_err());
        assert!(make_glyph_run_op(
            1,
            0.0,
            0.0,
            1,
            64,
            64,
            [0xFF; 4],
            vec![make_mono_glyph(0.0, 0.0, 0, 0, 4, 4, bad_f, 0.0)],
        )
        .validate()
        .is_err());
        assert!(make_glyph_run_op(
            1,
            0.0,
            0.0,
            1,
            64,
            64,
            [0xFF; 4],
            vec![make_mono_glyph(0.0, 0.0, 0, 0, 4, 4, 0.0, bad_f)],
        )
        .validate()
        .is_err());
    }
}

#[test]
fn t2_fa11_04_glyph_run_bridge_slot_mismatch_unbound_and_rgba8_rejection() {
    let (mock, mut bridge) = spawn_bridge("t2-fa11-04", MockFrescodConfig::default()).unwrap();
    let (r8_blob, r8_op) = make_r8_atlas_blob(1, 64, 32, 0xCC);
    let (rgba_blob, rgba_op) = make_solid_slot_blob(2, 64, 32, [0x10, 0x20, 0x30, 0xFF]);
    let mut out = Vec::new();
    send_frame_step(
        &mut bridge,
        1,
        1,
        1,
        320,
        240,
        FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN,
        &[r8_blob, rgba_blob],
        &[r8_op, rgba_op],
        &mut out,
    )
    .expect("initial slot bind");
    let init_ops = mock.wait_until(Duration::from_secs(1), |ops| {
        ops.iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::WindowPresent(_)))
    });
    assert!(
        init_ops
            .iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::WindowPresent(_))),
        "initial slot bind frame must emit WindowPresent"
    );
    assert_eq!(
        find_slot_sets(&init_ops, Some(TextureFormat::R8Unorm)).len(),
        1
    );
    assert_eq!(
        find_slot_sets(&init_ops, Some(TextureFormat::Rgba8UnormSrgb)).len(),
        1
    );

    let g = make_mono_glyph(0.0, 0.0, 0, 0, 8, 8, 0.0, 8.0);
    let cases = [
        (
            "unbound atlas_slot_id",
            make_glyph_run_op(10, 0.0, 0.0, 888, 64, 32, [0xFF; 4], vec![g]),
        ),
        (
            "RGBA8 slot rejected for glyph run",
            make_glyph_run_op(11, 0.0, 0.0, 2, 64, 32, [0xFF; 4], vec![g]),
        ),
        (
            "mismatched atlas_width",
            make_glyph_run_op(12, 0.0, 0.0, 1, 128, 32, [0xFF; 4], vec![g]),
        ),
        (
            "mismatched atlas_height",
            make_glyph_run_op(13, 0.0, 0.0, 1, 64, 64, [0xFF; 4], vec![g]),
        ),
    ];

    for (idx, (label, op)) in cases.into_iter().enumerate() {
        out.clear();
        mock.clear_ops();
        let err = send_frame_step(
            &mut bridge,
            1,
            1,
            2 + idx as u64,
            320,
            240,
            FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN,
            &[],
            &[op],
            &mut out,
        )
        .unwrap_err();
        assert!(
            matches!(err, BridgeError::Invalid(_)),
            "{label}: expected BridgeError::Invalid, got {err:?}"
        );
        assert!(!bridge.has_active_frame(), "{label}: must clear active frame");
        assert!(out.is_empty());
        let leak_ops = mock.snapshot_ops();
        assert!(
            !leak_ops.iter().any(|o| matches!(
                o.decoded,
                DecodedFrescoOp::WindowPresent(_)
                    | DecodedFrescoOp::WindowPresentDamage(_)
                    | DecodedFrescoOp::SceneNodeGlyphRun { .. }
            )),
            "{label}: rejected glyph run must not leak ops to MockFrescod"
        );
    }

    // Clear R8 slot 1, then verify NodeSetGlyphRun referencing cleared slot 1 is rejected.
    out.clear();
    mock.clear_ops();
    send_frame_step(
        &mut bridge,
        1,
        1,
        10,
        320,
        240,
        FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN,
        &[],
        &[SceneOp::SlotClear { slot_id: 1 }],
        &mut out,
    )
    .expect("SlotClear R8 slot 1");
    let clear_ops = mock.wait_until(Duration::from_secs(1), |ops| {
        ops.iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::WindowPresent(_)))
    });
    assert!(
        clear_ops
            .iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::SlotClear(_))),
        "SlotClear R8 slot 1 must emit OP_SLOT_CLEAR"
    );
    assert!(
        clear_ops
            .iter()
            .any(|o| matches!(o.decoded, DecodedFrescoOp::WindowPresent(_))),
        "SlotClear R8 slot 1 frame must emit WindowPresent"
    );

    out.clear();
    mock.clear_ops();
    let err_cleared = send_frame_step(
        &mut bridge,
        1,
        1,
        11,
        320,
        240,
        FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN,
        &[],
        &[make_glyph_run_op(14, 0.0, 0.0, 1, 64, 32, [0xFF; 4], vec![g])],
        &mut out,
    )
    .unwrap_err();
    assert!(matches!(err_cleared, BridgeError::Invalid(_)));
    assert!(!bridge.has_active_frame());
    assert!(out.is_empty());
    let cleared_leak = mock.snapshot_ops();
    assert!(
        !cleared_leak.iter().any(|o| matches!(
            o.decoded,
            DecodedFrescoOp::WindowPresent(_)
                | DecodedFrescoOp::WindowPresentDamage(_)
                | DecodedFrescoOp::SceneNodeGlyphRun { .. }
        )),
        "cleared-slot glyph run rejection must not leak ops to MockFrescod"
    );

    // Bridge stays healthy: re-bind slot 1 and commit a valid glyph run frame.
    mock.clear_ops();
    out.clear();
    let (r8_blob2, r8_op2) = make_r8_atlas_blob(1, 64, 32, 0xEE);
    send_frame_step(
        &mut bridge,
        1,
        1,
        12,
        320,
        240,
        FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN,
        &[r8_blob2],
        &[
            r8_op2,
            make_glyph_run_op(15, 4.0, 8.0, 1, 64, 32, token("text_primary").light_srgb, vec![g]),
        ],
        &mut out,
    )
    .expect("recovery frame after rejected glyph runs must succeed");
    let ops = mock.wait_for_frame_end(1, Duration::from_secs(1));
    assert_eq!(find_glyph_runs(&ops).len(), 1);
}

#[test]
fn t2_fa11_05_texture_persp_exact_homography_bounds_and_hostile_wire() {
    // 1. Raw wire length checks (!= 83) and invalid has_clip (> 1).
    assert_eq!(NODE_SET_TEXTURE_PERSP_LEN, 83);
    for bad_len in [2usize, 82, 84] {
        let mut raw = vec![0u8; bad_len];
        raw[0..2].copy_from_slice(&op::NODE_SET_TEXTURE_PERSP.to_le_bytes());
        assert!(
            matches!(
                SceneOp::decode(&raw),
                Err(WireError::LengthMismatch {
                    expected: 83,
                    actual
                }) if actual == bad_len
            ),
            "expected LengthMismatch for len {bad_len}"
        );
    }

    let valid_op = make_texture_persp_op(
        1,
        1,
        persp_rect_homography(10.0, 20.0, 100.0, 50.0),
        [0.0, 0.0, 1.0, 1.0],
        1.0,
        None,
    );
    let valid_bytes = valid_op.encode().unwrap();
    assert_eq!(valid_bytes.len(), 83);
    for bad_has_clip in [2u8, 255u8] {
        let mut bad = valid_bytes.clone();
        bad[66] = bad_has_clip;
        assert!(
            matches!(
                SceneOp::decode(&bad),
                Err(WireError::InvalidField("has_clip must be 0 or 1"))
            ),
            "has_clip={bad_has_clip} must be rejected"
        );
    }

    // 2. Assert exact accept/reject parity between peregrinus_wire and fresco_protocol.
    let check_parity = |label: &str,
                        h: [f32; 9],
                        uv: [f32; 4],
                        opacity: f32,
                        clip: Option<[f32; 4]>,
                        expect_ok: bool| {
        let wire_op = make_texture_persp_op(1, 1, h, uv, opacity, clip);
        let proto_p = TexturePerspParams {
            slot_id: 1,
            homography: h,
            uv_rect: uv,
            opacity,
            clip,
        };
        let wire_res = wire_op.validate();
        let proto_res = proto_p.validate();
        assert_eq!(
            wire_res.is_ok(),
            expect_ok,
            "{label}: wire validate expected ok={expect_ok}, got {wire_res:?}"
        );
        assert_eq!(
            proto_res.is_ok(),
            expect_ok,
            "{label}: fresco_protocol validate expected ok={expect_ok}, got {proto_res:?}"
        );
    };

    // Frozen constants sanity parity.
    assert_eq!(MAX_TEXTURE_PERSP_PROJ, TexturePerspParams::MAX_PROJ);
    assert_eq!(MAX_TEXTURE_PERSP_HOMOG_XY, TexturePerspParams::MAX_HOMOG_XY);
    assert_eq!(MIN_TEXTURE_PERSP_DET, TexturePerspParams::MIN_DET);
    assert_eq!(MIN_TEXTURE_PERSP_W, TexturePerspParams::W_MIN);

    let full_uv = [0.0, 0.0, 1.0, 1.0];

    // Exact accepted edges.
    check_parity("W_MIN exact edge", [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1e-3], full_uv, 1.0, None, true);
    check_parity("MIN_DET exact edge", [1.0 / 64.0, 0.0, 0.0, 0.0, 1.0 / 64.0, 0.0, 0.0, 0.0, 1.0], full_uv, 1.0, None, true);
    check_parity("MAX_HOMOG_XY & MAX_PROJ exact edge", [2_097_152.0, 0.0, 0.0, 0.0, 2_097_152.0, 0.0, 0.0, 0.0, 64.0], full_uv, 1.0, None, true);
    check_parity("MAX_COORD exact edge", [32_768.0, 0.0, 0.0, 0.0, 32_768.0, 0.0, 0.0, 0.0, 1.0], full_uv, 1.0, None, true);
    check_parity("realistic 3D keystone", persp_rotate_y(512.0, 320.0, 320.0, 200.0, 600.0, 35.0), full_uv, 0.5, Some([-32_768.0, -32_768.0, 32_768.0, 32_768.0]), true);

    // Exact rejected edges (1 step past bound).
    check_parity("W < W_MIN", [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0009999], full_uv, 1.0, None, false);
    check_parity("negative corner W", [100.0, 0.0, 0.0, 0.0, 100.0, 0.0, -2.0, 0.0, 1.0], full_uv, 1.0, None, false);
    check_parity("det < MIN_DET", [1.0 / 64.0, 0.0, 0.0, 0.0, 0.015_624_999, 0.0, 0.0, 0.0, 1.0], full_uv, 1.0, None, false);
    check_parity("collinear zero-area", [0.0, 0.0, 10.0, 0.0, 100.0, 0.0, 0.0, 0.0, 1.0], full_uv, 1.0, None, false);
    check_parity("h[0] > MAX_HOMOG_XY", [2_097_152.25, 0.0, 0.0, 0.0, 100.0, 0.0, 0.0, 0.0, 64.0], full_uv, 1.0, None, false);
    check_parity("h[8] > MAX_PROJ", [100.0, 0.0, 0.0, 0.0, 100.0, 0.0, 0.0, 0.0, 64.00001], full_uv, 1.0, None, false);
    check_parity("projective division > MAX_COORD", [400.0, 0.0, 0.0, 0.0, 400.0, 0.0, 0.0, 0.0, 0.01], full_uv, 1.0, None, false);
    check_parity("NaN entry", [f32::NAN, 0.0, 0.0, 0.0, 100.0, 0.0, 0.0, 0.0, 1.0], full_uv, 1.0, None, false);
    check_parity("+Inf entry", [f32::INFINITY, 0.0, 0.0, 0.0, 100.0, 0.0, 0.0, 0.0, 1.0], full_uv, 1.0, None, false);
    check_parity("-Inf entry", [100.0, 0.0, 0.0, 0.0, 100.0, 0.0, f32::NEG_INFINITY, 0.0, 1.0], full_uv, 1.0, None, false);
    check_parity("inverted uv_rect u", persp_rect_homography(0.0, 0.0, 100.0, 100.0), [0.8, 0.0, 0.2, 1.0], 1.0, None, false);
    check_parity("uv_rect > 1", persp_rect_homography(0.0, 0.0, 100.0, 100.0), [0.0, 0.0, 1.01, 1.0], 1.0, None, false);
    check_parity("uv_rect < 0", persp_rect_homography(0.0, 0.0, 100.0, 100.0), [-0.01, 0.0, 1.0, 1.0], 1.0, None, false);
    check_parity("opacity > 1", persp_rect_homography(0.0, 0.0, 100.0, 100.0), full_uv, 1.01, None, false);
    check_parity("opacity < 0", persp_rect_homography(0.0, 0.0, 100.0, 100.0), full_uv, -0.01, None, false);
    check_parity("opacity NaN", persp_rect_homography(0.0, 0.0, 100.0, 100.0), full_uv, f32::NAN, None, false);
    check_parity("inverted clip", persp_rect_homography(0.0, 0.0, 100.0, 100.0), full_uv, 1.0, Some([50.0, 0.0, 10.0, 100.0]), false);
    check_parity("clip > MAX_COORD", persp_rect_homography(0.0, 0.0, 100.0, 100.0), full_uv, 1.0, Some([0.0, 0.0, 32_769.0, 100.0]), false);
}

#[test]
fn t2_fa11_06_part3_trailing_byte_and_deterministic_mutation_fuzzing() {
    // 1. Exact trailing 1-byte smuggling rejection across all Part 3 ops.
    let (_, r8_set_op) = make_r8_atlas_blob(1, 32, 32, 0xAA);
    let r8_upd_op = make_r8_slot_update_region(1, 2, 3, 4, 5, vec![0xBB; 20]);
    let glyph_mono_op = make_glyph_run_op(
        10,
        10.0,
        20.0,
        1,
        64,
        64,
        token("text_primary").light_srgb,
        vec![make_mono_glyph(0.0, 0.0, 0, 0, 8, 12, 0.0, 10.0)],
    );
    let glyph_color_op = make_glyph_run_op(
        11,
        10.0,
        20.0,
        1,
        64,
        64,
        [0xFF; 4],
        vec![make_color_emoji_glyph(12.0, 0.0, 8, 8, 16, 16, 0.0, 14.0)],
    );
    let persp_unclipped = make_texture_persp_op(
        12,
        2,
        persp_rect_homography(0.0, 0.0, 128.0, 64.0),
        [0.0, 0.0, 1.0, 1.0],
        1.0,
        None,
    );
    let persp_clipped = make_texture_persp_op(
        13,
        2,
        persp_rotate_y(256.0, 256.0, 160.0, 120.0, 600.0, 30.0),
        [0.1, 0.1, 0.9, 0.9],
        0.8,
        Some([100.0, 100.0, 400.0, 400.0]),
    );

    let seeds: Vec<(&str, Vec<u8>)> = [
        ("R8 SlotSetBlob", r8_set_op),
        ("R8 SlotUpdateRegion", r8_upd_op),
        ("NodeSetGlyphRun(mono)", glyph_mono_op),
        ("NodeSetGlyphRun(color)", glyph_color_op),
        ("NodeSetTexturePersp(unclipped)", persp_unclipped),
        ("NodeSetTexturePersp(clipped)", persp_clipped),
    ]
    .into_iter()
    .map(|(name, op)| {
        let bytes = op.encode().expect("seed must encode");
        assert_eq!(SceneOp::decode(&bytes).expect("seed must decode"), op);
        (name, bytes)
    })
    .collect();

    for (name, bytes) in &seeds {
        let mut smuggled = bytes.clone();
        smuggled.push(0x00);
        assert!(
            SceneOp::decode(&smuggled).is_err(),
            "{name}: trailing +1 byte smuggling MUST be rejected"
        );
    }

    // 2. Deterministic 2,000-case Part 3 byte-mutation fuzzer (0 panics, real accept & reject paths).
    struct SplitMix64(u64);
    impl SplitMix64 {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
        fn next_usize(&mut self, bound: usize) -> usize {
            (self.next_u64() as usize) % bound
        }
        fn next_u8(&mut self) -> u8 {
            self.next_u64() as u8
        }
    }

    let mut rng = SplitMix64(0xFA11_2026_1228_0001);
    let mut accepted = 0usize;
    let mut rejected = 0usize;

    for i in 0..2_000usize {
        let (_, seed) = &seeds[rng.next_usize(seeds.len())];
        let mut buf = seed.clone();
        match i % 5 {
            // Single bit flip inside payload (skipping opcode sometimes, flipping opcode sometimes).
            0 if !buf.is_empty() => {
                let idx = rng.next_usize(buf.len());
                buf[idx] ^= 1u8 << rng.next_usize(8);
            }
            // Truncation to arbitrary length.
            1 => {
                let new_len = rng.next_usize(buf.len().saturating_add(1));
                buf.truncate(new_len);
            }
            // Append 1..=8 random bytes.
            2 => {
                let extra = 1 + rng.next_usize(8);
                for _ in 0..extra {
                    buf.push(rng.next_u8());
                }
            }
            // Corrupt a 4-byte chunk with extreme values (NaN / Inf / u32::MAX / 0).
            3 if buf.len() >= 6 => {
                let idx = 2 + rng.next_usize(buf.len() - 5);
                let pattern = match rng.next_usize(4) {
                    0 => 0xFFFF_FFFFu32,
                    1 => f32::NAN.to_bits(),
                    2 => f32::INFINITY.to_bits(),
                    _ => 0x8000_0000u32,
                };
                buf[idx..idx + 4].copy_from_slice(&pattern.to_le_bytes());
            }
            // Unmutated or minor byte tweak inside an already-valid byte (e.g. rgba/pixel byte).
            _ => {
                if rng.next_usize(4) == 0 {
                    // Keep exact seed so accepted > 0 is genuinely exercised too.
                } else if buf.len() > 4 {
                    let idx = rng.next_usize(buf.len());
                    buf[idx] = rng.next_u8();
                }
            }
        }

        if let Ok(rec) = Record::new(tag::OP, buf.clone()) {
            if let Ok(GuestMessage::Op(op_rec)) = GuestMessage::decode_record(rec) {
                if op_rec.decode_scene_op().is_ok() {
                    accepted += 1;
                } else {
                    rejected += 1;
                }
            } else {
                rejected += 1;
            }
        } else {
            rejected += 1;
        }
    }

    assert_eq!(accepted + rejected, 2_000);
    assert!(
        accepted > 50 && rejected > 1_000,
        "Part 3 mutation fuzzer must exercise both accept and reject paths (accepted={accepted}, rejected={rejected})"
    );
}
