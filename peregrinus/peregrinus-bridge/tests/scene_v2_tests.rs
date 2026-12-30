use std::collections::HashMap;
use std::io::{Cursor, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use aqueduct::{classes::CLASS_DISPLAY, flag, Connection as AqConn, MAX_PAYLOAD};
use forum_ctl::{FromStatus, ToStatus};
use fresco_client::Connection as FrescoConn;
use fresco_protocol::{
    color_atlas_slot, control, decode, encode, scene_ops, AppearancePayload,
    FillPaint as FrescoFillPaint, FillParams, FillTransformParams, FontClosePayload,
    FontOpenPayload, FontOpenResponse, GlyphRunParams, GroupParams, InputKeyEvent,
    InputPointerButtonEvent, InputPointerMotionEvent, PlaceParams, PopupCreatePayload,
    PopupDismissedEvent, PopupPlacePayload, PopupPlacedEvent, RectParams, SceneNodeClearPayload,
    SceneNodeSetPayload, SlotClearPayload, SlotKind, SlotSetPayload, SlotSetShmPayload,
    SlotUpdateRegionPayload, TextMeasurePayload, TextMeasureResponse, TextRunInstallPayload,
    TextureFormat, TextureParams, TexturePerspParams, TextureXfParams, WindowCreateReply,
    WindowDestroyPayload, WindowFocusChangedEvent, WindowPresentDamagePayload,
    WindowPresentPayload, GLYPH_COLOR,
};
use peregrinus_bridge::scene_v2::{
    srgb_byte_to_linear, srgb_rgba_to_f32, srgb_to_linear_rgba, translate_fill_paint, NodeKind,
    WindowSceneV2State, MAX_V2_FONTS_PER_CONN, MAX_V2_GROUPS_PER_WINDOW, MAX_V2_GROUP_DEPTH,
    MAX_V2_NODES_PER_WINDOW, MAX_V2_POPUPS_PER_CONN,
};
use peregrinus_bridge::{
    BridgeError, ForumMenuClient, FrescoBridge, FrescoBridgeConfig, SliceGuestMemory,
};
use peregrinus_wire::{
    appearance_scheme, fill_rule, fill_verb, focus_cause, group_flags, popup_align, popup_dismiss,
    popup_side, tag, Ack, AppMenuItem, AppMenuMessage, AppMenuPicked, AppMenuSection, FillPaint,
    FontOpen, FrameBegin, GlyphInstance as WireGlyphInstance, GradientStop, GuestMessage,
    HostMessage, InputEvent, OpRecord, PixelFormat, PopupEvent, PopupOpen, PopupPlace, SceneOp,
    TextMeasure, WindowHeader, WireError, COLOR_ATLAS_SLOT_XOR, FEATURE_APPEARANCE,
    FEATURE_APP_MENU, FEATURE_GLYPH_RUN, FEATURE_POPUPS, FEATURE_SCENE_V2, FEATURE_TEXTURE_PERSP,
    GLYPH_COLOR_FLAG, MAX_TEXTURE_PERSP_HOMOG_XY, MAX_TEXTURE_PERSP_PROJ,
};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone)]
struct RecordedWire {
    op: u16,
    flags: u16,
    payload: Vec<u8>,
}

#[derive(Debug, Clone)]
struct MockFrescodConfig {
    scale_milli: u32,
    initial_appearance: AppearancePayload,
    missing_fonts: Vec<String>,
    dedup_fonts: bool,
}

impl Default for MockFrescodConfig {
    fn default() -> Self {
        Self {
            scale_milli: 1000,
            initial_appearance: AppearancePayload {
                scheme: appearance_scheme::LIGHT,
                high_contrast: false,
                accent: 0,
                text_size_milli: 1000,
            },
            missing_fonts: Vec::new(),
            dedup_fonts: true,
        }
    }
}

type MockFrescodV2Handle = (
    mpsc::Receiver<RecordedWire>,
    mpsc::Sender<Vec<(u16, Vec<u8>)>>,
    thread::JoinHandle<()>,
);

type TestBridgeHandle = (
    FrescoBridge,
    mpsc::Receiver<RecordedWire>,
    mpsc::Sender<Vec<(u16, Vec<u8>)>>,
    thread::JoinHandle<()>,
);

fn spawn_mock_frescod_v2(stream: UnixStream, cfg: MockFrescodConfig) -> MockFrescodV2Handle {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
    let (tx, rx) = mpsc::channel();
    let (ev_tx, ev_rx) = mpsc::channel::<Vec<(u16, Vec<u8>)>>();
    let handle = thread::spawn(move || {
        let mut conn = AqConn::wrap(stream).expect("mock frescod wrap");
        conn.set_cache_cap(64 * 1024 * 1024);
        let mut next_win = 10u32;
        let mut next_font = 100u32;
        let mut font_by_name: HashMap<String, u32> = HashMap::new();
        loop {
            while let Ok(events) = ev_rx.try_recv() {
                for (op, payload) in events {
                    let _ = conn.send_message(CLASS_DISPLAY, op, flag::ASYNC_EVENT, &payload);
                }
            }
            match conn.recv_message() {
                Ok(msg) => {
                    assert!(
                        msg.payload.len() <= MAX_PAYLOAD as usize,
                        "Aqueduct message {} > MAX_PAYLOAD",
                        msg.payload.len()
                    );
                    let _ = tx.send(RecordedWire {
                        op: msg.op,
                        flags: msg.flags,
                        payload: msg.payload.clone(),
                    });
                    match msg.op {
                        control::OP_WINDOW_CREATE | control::OP_POPUP_CREATE => {
                            let id = next_win;
                            next_win += 1;
                            let reply = encode(&WindowCreateReply {
                                window_id: id,
                                scale_milli: cfg.scale_milli,
                            })
                            .expect("encode WindowCreateReply");
                            let _ =
                                conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &reply);
                        }
                        control::OP_POPUP_PLACE => {
                            let _ =
                                conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &[]);
                        }
                        control::OP_APPEARANCE => {
                            let reply =
                                encode(&cfg.initial_appearance).expect("encode AppearancePayload");
                            let _ =
                                conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &reply);
                        }
                        control::OP_FONT_OPEN => {
                            let req: FontOpenPayload =
                                decode(&msg.payload).expect("decode FontOpenPayload");
                            let resp = if cfg.missing_fonts.contains(&req.name) {
                                FontOpenResponse {
                                    font_id: 0,
                                    units_per_em: 0,
                                    ascent_units: 0,
                                    descent_units: 0,
                                    mono_advance_units: 0,
                                }
                            } else {
                                let font_id = if cfg.dedup_fonts {
                                    *font_by_name.entry(req.name.clone()).or_insert_with(|| {
                                        let id = next_font;
                                        next_font += 1;
                                        id
                                    })
                                } else {
                                    let id = next_font;
                                    next_font += 1;
                                    id
                                };
                                FontOpenResponse {
                                    font_id,
                                    units_per_em: 1000,
                                    ascent_units: 800,
                                    descent_units: -200,
                                    mono_advance_units: if req.name.contains("mono") {
                                        600
                                    } else {
                                        0
                                    },
                                }
                            };
                            let reply = encode(&resp).expect("encode FontOpenResponse");
                            let _ =
                                conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &reply);
                        }
                        control::OP_TEXT_MEASURE => {
                            let req: TextMeasurePayload =
                                decode(&msg.payload).expect("decode TextMeasurePayload");
                            let resp = TextMeasureResponse {
                                width_px: (req.text.chars().count() as f32) * req.size_px * 0.6,
                                ascent_px: req.size_px * 0.8,
                                descent_px: -req.size_px * 0.2,
                            };
                            let reply = encode(&resp).expect("encode TextMeasureResponse");
                            let _ =
                                conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &reply);
                        }
                        control::OP_SLOT_SET_SHM => {
                            let _ = conn.take_fds(1);
                        }
                        _ => {}
                    }
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::TimedOut
                        || e.kind() == std::io::ErrorKind::WouldBlock =>
                {
                    continue;
                }
                Err(_) => break,
            }
        }
    });
    (rx, ev_tx, handle)
}

fn new_test_bridge(cfg: MockFrescodConfig) -> TestBridgeHandle {
    let (client_s, server_s) = UnixStream::pair().expect("UnixStream::pair");
    client_s
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set_read_timeout");
    let (rx, ev_tx, server_thread) = spawn_mock_frescod_v2(server_s, cfg);
    let fresco = FrescoConn::wrap(client_s).expect("FrescoConn::wrap");
    let bridge = FrescoBridge::new(fresco, FrescoBridgeConfig::default());
    (bridge, rx, ev_tx, server_thread)
}

fn drain_recorded(rx: &mpsc::Receiver<RecordedWire>) -> Vec<RecordedWire> {
    let mut out = Vec::new();
    while let Ok(item) = rx.try_recv() {
        out.push(item);
    }
    out
}

fn read_all_host_messages(buf: &[u8]) -> Vec<HostMessage> {
    let mut cur = Cursor::new(buf);
    let mut out = Vec::new();
    while let Some(msg) = HostMessage::read_from(&mut cur).expect("decode HostMessage") {
        out.push(msg);
    }
    out
}

fn make_op(op: SceneOp) -> GuestMessage {
    let encoded = op.encode().expect("encode SceneOp");
    GuestMessage::Op(OpRecord::decode(&encoded).expect("decode OpRecord"))
}

fn frame_begin(window: u32, version: u64, features: u32) -> FrameBegin {
    FrameBegin {
        window,
        epoch: 1,
        base: 0,
        version,
        width: 640,
        height: 480,
        features,
    }
}

fn approx_eq(a: f32, b: f32, eps: f32) -> bool {
    (a - b).abs() <= eps
}

// ---------------------------------------------------------------------------
// 1. IEC 61966-2-1 sRGB -> Linear & GradientStop sRGB Preservation
// ---------------------------------------------------------------------------

#[test]
fn srgb_to_linear_iec_61966_2_1_exact_values() {
    assert_eq!(srgb_byte_to_linear(0), 0.0);
    assert_eq!(srgb_byte_to_linear(255), 1.0);

    // Linear toe: 10/255 = 0.039215688 <= 0.04045 -> v / 12.92
    let v10 = 10.0f32 / 255.0;
    assert!(v10 <= 0.04045);
    assert!(approx_eq(srgb_byte_to_linear(10), v10 / 12.92, 1e-7));

    // Gamma curve: 11/255 = 0.043137256 > 0.04045 -> ((v + 0.055) / 1.055)^2.4
    let v11 = 11.0f32 / 255.0;
    assert!(v11 > 0.04045);
    let expected_11 = ((v11 + 0.055) / 1.055).powf(2.4);
    assert!(approx_eq(srgb_byte_to_linear(11), expected_11, 1e-7));

    // Midpoint 128 -> ~0.2158605 (distinct from naive 128/255 = 0.50196)
    let lin128 = srgb_byte_to_linear(128);
    assert!(approx_eq(lin128, 0.215_860_5, 1e-5));
    assert!((lin128 - (128.0 / 255.0)).abs() > 0.25);

    // Atrium accent_400 (#BD7F3A = [189, 127, 58]) with alpha 128 (stays linear)
    let accent = [189u8, 127, 58, 128];
    let lin = srgb_to_linear_rgba(accent);
    assert!(approx_eq(lin[0], ((189.0f32 / 255.0 + 0.055) / 1.055).powf(2.4), 1e-6));
    assert!(approx_eq(lin[1], ((127.0f32 / 255.0 + 0.055) / 1.055).powf(2.4), 1e-6));
    assert!(approx_eq(lin[2], ((58.0f32 / 255.0 + 0.055) / 1.055).powf(2.4), 1e-6));
    assert!(approx_eq(lin[3], 128.0 / 255.0, 1e-7));

    // GradientStop sRGB helper does NOT linearize
    let srgb = srgb_rgba_to_f32(accent);
    assert!(approx_eq(srgb[0], 189.0 / 255.0, 1e-7));
    assert!(approx_eq(srgb[1], 127.0 / 255.0, 1e-7));
    assert!(approx_eq(srgb[2], 58.0 / 255.0, 1e-7));
    assert!(approx_eq(srgb[3], 128.0 / 255.0, 1e-7));

    // translate_fill_paint: Solid linearizes RGB, Linear/Radial stops remain sRGB
    let solid = translate_fill_paint(&FillPaint::Solid { rgba: accent });
    assert_eq!(
        solid,
        FrescoFillPaint::Solid {
            r: lin[0],
            g: lin[1],
            b: lin[2],
            a: lin[3],
        }
    );

    let linear = translate_fill_paint(&FillPaint::Linear {
        x0: 0.0,
        y0: 0.0,
        x1: 100.0,
        y1: 0.0,
        stops: vec![GradientStop {
            offset: 0.5,
            rgba: [128, 64, 32, 200],
        }],
    });
    match linear {
        FrescoFillPaint::Linear { stops, .. } => {
            assert_eq!(stops.len(), 1);
            assert!(approx_eq(stops[0].r, 128.0 / 255.0, 1e-7));
            assert!(approx_eq(stops[0].g, 64.0 / 255.0, 1e-7));
            assert!(approx_eq(stops[0].b, 32.0 / 255.0, 1e-7));
            assert!(approx_eq(stops[0].a, 200.0 / 255.0, 1e-7));
        }
        other => panic!("expected Linear paint, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 2. All 7 Scene v2 Ops Wire Translation + Single-Bracket Framing + v1 Rect Linearization
// ---------------------------------------------------------------------------

#[test]
fn all_seven_scene_v2_ops_wire_translation_and_frame_bracketing() {
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let mem = SliceGuestMemory::default();
    let now = Instant::now();
    let mut out = Vec::new();

    // Open a font first so NodeSetTextRun has an owned font_id.
    bridge
        .handle_guest_message(
            GuestMessage::FontOpen(FontOpen {
                req_id: 7,
                name: "system-sans".to_owned(),
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("FontOpen");
    let font_msgs = read_all_host_messages(&out);
    out.clear();
    let font_id = match font_msgs.as_slice() {
        [HostMessage::FontReply(r)] => {
            assert_eq!(r.req_id, 7);
            assert_ne!(r.font_id, 0);
            r.font_id
        }
        other => panic!("expected FontReply, got {other:?}"),
    };

    // Upload a 4x4 RGBA8 blob for NodeSetTextureXf.
    let pixels = vec![0xAAu8; 4 * 4 * 4];
    let sha256: [u8; 32] = Sha256::digest(&pixels).into();
    bridge
        .handle_guest_message(GuestMessage::Blob(pixels), &mem, Some(&mut out), now)
        .expect("Blob");

    // Begin a FEATURE_SCENE_V2 frame and emit all 7 v2 ops + v1 NodeSetRect.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin");

    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotSetBlob {
                slot_id: 5,
                width: 4,
                height: 4,
                format: PixelFormat::Rgba8,
                sha256,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotSetBlob");

    // 0x0015 NodeSetGroup (root group 10 and child group 11)
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetGroup {
                node_id: 10,
                parent: None,
                order: 1,
                transform: [1.0, 0.0, 0.0, 1.0, 12.0, 24.0],
                clip: Some([0.0, 0.0, 300.0, 200.0]),
                opacity: 0.9,
                flags: group_flags::ISOLATE,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetGroup root");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetGroup {
                node_id: 11,
                parent: Some(10),
                order: 2,
                transform: [2.0, 0.0, 0.0, 2.0, 4.0, 6.0],
                clip: None,
                opacity: 1.0,
                flags: group_flags::SCROLL,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetGroup child");

    // 0x0014 NodeSetRectRounded
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetRectRounded {
                node_id: 20,
                z: 5,
                x: 8.0,
                y: 12.0,
                w: 120.0,
                h: 32.0,
                radius: 6.0,
                rgba: [189, 127, 58, 255],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetRectRounded");

    // 0x0010 v1 NodeSetRect (must also linearize sRGB!)
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetRect {
                node_id: 21,
                z: 1,
                x: 0,
                y: 0,
                width: 40,
                height: 20,
                rgba: [128, 128, 128, 128],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetRect");

    // 0x0016 NodePlace (place rect 20 into group 11)
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodePlace {
                node_id: 20,
                parent: Some(11),
                order: 7,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodePlace");

    // 0x0017 NodeSetFill (Solid, Linear, Radial, and empty path)
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetFill {
                node_id: 30,
                rule: fill_rule::NONZERO,
                transform: [1.0, 0.0, 0.0, 1.0, 5.0, 10.0],
                opacity: 0.75,
                clip: Some([0.0, 0.0, 100.0, 100.0]),
                paint: FillPaint::Solid {
                    rgba: [128, 64, 32, 200],
                },
                verbs: vec![fill_verb::MOVE, fill_verb::LINE, fill_verb::LINE, fill_verb::CLOSE],
                points: vec![[0.0, 0.0], [10.0, 0.0], [10.0, 10.0]],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetFill Solid");

    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetFill {
                node_id: 31,
                rule: fill_rule::EVEN_ODD,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                opacity: 1.0,
                clip: None,
                paint: FillPaint::Linear {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 50.0,
                    y1: 0.0,
                    stops: vec![
                        GradientStop {
                            offset: 0.0,
                            rgba: [128, 0, 0, 255],
                        },
                        GradientStop {
                            offset: 1.0,
                            rgba: [0, 128, 255, 128],
                        },
                    ],
                },
                verbs: vec![fill_verb::MOVE, fill_verb::LINE, fill_verb::CLOSE],
                points: vec![[0.0, 0.0], [50.0, 50.0]],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetFill Linear");

    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetFill {
                node_id: 32,
                rule: fill_rule::NONZERO,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                opacity: 1.0,
                clip: None,
                paint: FillPaint::Radial {
                    cx: 25.0,
                    cy: 25.0,
                    radius: 25.0,
                    stops: vec![GradientStop {
                        offset: 0.25,
                        rgba: [64, 128, 192, 255],
                    }],
                },
                verbs: Vec::new(),
                points: Vec::new(),
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetFill Radial empty path");

    // 0x0018 NodeSetFillTransform (on existing Fill 30)
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetFillTransform {
                node_id: 30,
                transform: [1.0, 0.0, 0.0, 1.0, 42.0, 84.0],
                opacity: 0.5,
                clip: Some([1.0, 2.0, 50.0, 60.0]),
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetFillTransform");

    // 0x0019 NodeSetTextureXf (referencing guest slot_id 5)
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetTextureXf {
                node_id: 40,
                slot_id: 5,
                transform: [1.0, 0.0, 0.0, 1.0, 16.0, 32.0],
                w: 64.0,
                h: 48.0,
                uv_rect: [0.25, 0.25, 0.75, 0.75],
                opacity: 0.8,
                clip: Some([0.0, 0.0, 100.0, 100.0]),
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetTextureXf");

    // 0x001A NodeSetTextRun (weight == 0 normalized to 400 + explicit weight 600)
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetTextRun {
                node_id: 50,
                font_id,
                size_px: 14.0,
                weight: 0,
                x: 16.0,
                y: 20.0,
                rgba: [189, 127, 58, 255],
                text: "Atrium".to_owned(),
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetTextRun default weight");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetTextRun {
                node_id: 51,
                font_id,
                size_px: 16.0,
                weight: 600,
                x: 16.0,
                y: 44.0,
                rgba: [255, 255, 255, 128],
                text: "Bold".to_owned(),
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetTextRun explicit weight");

    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .expect("End");

    // Verify Ack emitted.
    let acks = read_all_host_messages(&out);
    assert_eq!(
        acks,
        vec![HostMessage::Ack(Ack::Holds {
            window: 1,
            epoch: 1,
            version: 1,
        })]
    );

    // Also test NodeSetFillTransform on non-Fill (rect node 20) fails closed!
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 2, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin 2");
    let err = bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetFillTransform {
                node_id: 20,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                opacity: 1.0,
                clip: None,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect_err("NodeSetFillTransform on Rect must fail");
    assert!(matches!(err, BridgeError::Invalid(_)));

    drop(bridge);
    let _ = server_thread.join();
    let ops = drain_recorded(&rx);

    // Frame bracketing: exactly ONE OP_SCENE_FRAME_BEGIN, ONE OP_SCENE_FRAME_END, ONE OP_WINDOW_PRESENT
    let begin_idx: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(i, m)| (m.op == control::OP_SCENE_FRAME_BEGIN).then_some(i))
        .collect();
    let end_idx: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(i, m)| (m.op == control::OP_SCENE_FRAME_END).then_some(i))
        .collect();
    let present_idx: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(i, m)| (m.op == control::OP_WINDOW_PRESENT).then_some(i))
        .collect();
    assert_eq!(begin_idx.len(), 1, "must emit single OP_SCENE_FRAME_BEGIN");
    assert_eq!(end_idx.len(), 1, "must emit single OP_SCENE_FRAME_END");
    assert_eq!(present_idx.len(), 1, "must emit single OP_WINDOW_PRESENT");
    assert!(begin_idx[0] < end_idx[0] && end_idx[0] < present_idx[0]);

    // Decode all OP_SCENE_NODE_SET messages and verify zero stray ATRIUM_CORE_TEXTURE.
    let node_sets: Vec<SceneNodeSetPayload> = ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .map(|m| decode(&m.payload).expect("decode SceneNodeSetPayload"))
        .collect();
    assert!(
        !node_sets
            .iter()
            .any(|ns| ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE),
        "FEATURE_SCENE_V2 SlotSetBlob must NOT auto-install stray ATRIUM_CORE_TEXTURE"
    );

    // Groups: root + child (child parent matches root's Fresco node_id)
    let groups: Vec<(u32, GroupParams)> = node_sets
        .iter()
        .filter(|ns| ns.op_id == scene_ops::ATRIUM_CORE_GROUP)
        .map(|ns| (ns.node_id, decode(&ns.params).expect("GroupParams")))
        .collect();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].1.parent, None);
    assert_eq!(groups[0].1.order, 1);
    assert_eq!(groups[0].1.clip, Some([0.0, 0.0, 300.0, 200.0]));
    assert_eq!(groups[0].1.flags, group_flags::ISOLATE);
    assert_eq!(groups[1].1.parent, Some(groups[0].0));
    assert_eq!(groups[1].1.order, 2);
    assert_eq!(groups[1].1.flags, group_flags::SCROLL);

    // Rects: rounded + v1 rect (both linearized!)
    let rects: Vec<(u32, RectParams)> = node_sets
        .iter()
        .filter(|ns| ns.op_id == scene_ops::ATRIUM_CORE_RECT)
        .map(|ns| (ns.node_id, decode(&ns.params).expect("RectParams")))
        .collect();
    assert_eq!(rects.len(), 2);
    let expected_accent = srgb_to_linear_rgba([189, 127, 58, 255]);
    assert_eq!(rects[0].1.radius, 6.0);
    assert!(approx_eq(rects[0].1.r, expected_accent[0], 1e-6));
    assert!(approx_eq(rects[0].1.g, expected_accent[1], 1e-6));
    assert!(approx_eq(rects[0].1.b, expected_accent[2], 1e-6));
    assert!(approx_eq(rects[0].1.a, 1.0, 1e-6));
    let expected_mid = srgb_to_linear_rgba([128, 128, 128, 128]);
    assert_eq!(rects[1].1.radius, 0.0);
    assert!(approx_eq(rects[1].1.r, expected_mid[0], 1e-6));
    assert!(approx_eq(rects[1].1.a, 128.0 / 255.0, 1e-6));

    // Place: rect 20 placed under child group 11 with translated Fresco IDs
    let places: Vec<(u32, PlaceParams)> = node_sets
        .iter()
        .filter(|ns| ns.op_id == scene_ops::ATRIUM_CORE_PLACE)
        .map(|ns| (ns.node_id, decode(&ns.params).expect("PlaceParams")))
        .collect();
    assert_eq!(places.len(), 1);
    assert_eq!(places[0].0, rects[0].0);
    assert_eq!(places[0].1.parent, Some(groups[1].0));
    assert_eq!(places[0].1.order, 7);

    // Fills: Solid (linear), Linear (sRGB stops), Radial (sRGB stops + empty path)
    let fills: Vec<(u32, FillParams)> = node_sets
        .iter()
        .filter(|ns| ns.op_id == scene_ops::ATRIUM_CORE_FILL)
        .map(|ns| (ns.node_id, decode(&ns.params).expect("FillParams")))
        .collect();
    assert_eq!(fills.len(), 3);
    let expected_solid = srgb_to_linear_rgba([128, 64, 32, 200]);
    assert_eq!(
        fills[0].1.paint,
        FrescoFillPaint::Solid {
            r: expected_solid[0],
            g: expected_solid[1],
            b: expected_solid[2],
            a: expected_solid[3],
        }
    );
    match &fills[1].1.paint {
        FrescoFillPaint::Linear { stops, .. } => {
            assert_eq!(stops.len(), 2);
            assert!(approx_eq(stops[0].r, 128.0 / 255.0, 1e-6));
            assert!(approx_eq(stops[1].g, 128.0 / 255.0, 1e-6));
            assert!(approx_eq(stops[1].a, 128.0 / 255.0, 1e-6));
        }
        other => panic!("expected Linear paint, got {other:?}"),
    }
    assert!(fills[2].1.verbs.is_empty());
    assert!(fills[2].1.points.is_empty());

    // FillTransform
    let fill_xfs: Vec<(u32, FillTransformParams)> = node_sets
        .iter()
        .filter(|ns| ns.op_id == scene_ops::ATRIUM_CORE_FILL_TRANSFORM)
        .map(|ns| (ns.node_id, decode(&ns.params).expect("FillTransformParams")))
        .collect();
    assert_eq!(fill_xfs.len(), 1);
    assert_eq!(fill_xfs[0].0, fills[0].0);
    assert_eq!(fill_xfs[0].1.transform, [1.0, 0.0, 0.0, 1.0, 42.0, 84.0]);
    assert_eq!(fill_xfs[0].1.opacity, 0.5);

    // TextureXf: slot_id resolved to Fresco slot_id (1, NOT raw guest 5)
    let tex_xfs: Vec<TextureXfParams> = node_sets
        .iter()
        .filter(|ns| ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE_XF)
        .map(|ns| decode(&ns.params).expect("TextureXfParams"))
        .collect();
    assert_eq!(tex_xfs.len(), 1);
    assert_eq!(tex_xfs[0].slot_id, 1);
    assert_eq!(tex_xfs[0].uv_rect, [0.25, 0.25, 0.75, 0.75]);
    assert_eq!(tex_xfs[0].opacity, 0.8);

    // TextRuns: weight 0 normalized to 400, explicit 600 preserved, linear RGBA
    let text_runs: Vec<TextRunInstallPayload> = ops
        .iter()
        .filter(|m| m.op == control::OP_TEXT_RUN_INSTALL)
        .map(|m| decode(&m.payload).expect("TextRunInstallPayload"))
        .collect();
    assert_eq!(text_runs.len(), 2);
    assert_eq!(text_runs[0].font_id, font_id);
    assert_eq!(text_runs[0].weight, 400);
    assert_eq!(text_runs[0].text, "Atrium");
    assert!(approx_eq(text_runs[0].r, expected_accent[0], 1e-6));
    assert_eq!(text_runs[1].weight, 600);
    assert_eq!(text_runs[1].text, "Bold");
    assert!(approx_eq(text_runs[1].a, 128.0 / 255.0, 1e-6));
}

// ---------------------------------------------------------------------------
// 3. Mixed Surface + Scene v2 Single-Bracket Framing & Unbound Slot Rejection
// ---------------------------------------------------------------------------

#[test]
fn mixed_surface_and_scene_v2_frame_single_bracket_and_unbound_slot_rejected() {
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let mem = SliceGuestMemory::default();
    let now = Instant::now();
    let mut out = Vec::new();

    let pixels = vec![0x55u8; 4 * 4 * 4];
    let sha256: [u8; 32] = Sha256::digest(&pixels).into();
    bridge
        .handle_guest_message(GuestMessage::Blob(pixels), &mem, Some(&mut out), now)
        .expect("Blob");

    // Ordering A: SlotSetBlob -> NodeSetRectRounded -> NodeSetTextureXf
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin A");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotSetBlob {
                slot_id: 1,
                width: 4,
                height: 4,
                format: PixelFormat::Rgba8,
                sha256,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotSetBlob A");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetRectRounded {
                node_id: 1,
                z: 0,
                x: 0.0,
                y: 0.0,
                w: 50.0,
                h: 20.0,
                radius: 4.0,
                rgba: [10, 20, 30, 255],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Rect A");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetTextureXf {
                node_id: 2,
                slot_id: 1,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                w: 4.0,
                h: 4.0,
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                opacity: 1.0,
                clip: None,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("TextureXf A");
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .expect("End A");

    // Ordering B: NodeSetRectRounded -> SlotSetBlob -> NodeSetTextureXf
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 2, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin B");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetRectRounded {
                node_id: 3,
                z: 0,
                x: 5.0,
                y: 5.0,
                w: 40.0,
                h: 20.0,
                radius: 2.0,
                rgba: [40, 50, 60, 255],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Rect B");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotSetBlob {
                slot_id: 2,
                width: 4,
                height: 4,
                format: PixelFormat::Rgba8,
                sha256,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotSetBlob B");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetTextureXf {
                node_id: 4,
                slot_id: 2,
                transform: [1.0, 0.0, 0.0, 1.0, 10.0, 10.0],
                w: 4.0,
                h: 4.0,
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                opacity: 1.0,
                clip: None,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("TextureXf B");
    bridge
        .handle_guest_message(GuestMessage::End { version: 2 }, &mem, Some(&mut out), now)
        .expect("End B");

    // Ordering C: SlotUpdateRegion(2x2) + NodeSetRectRounded -> must use OP_WINDOW_PRESENT (not damage-scissored)
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 3, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin C");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotUpdateRegion {
                slot_id: 1,
                x: 0,
                y: 0,
                width: 2,
                height: 2,
                format: PixelFormat::Rgba8,
                pixels: vec![0xFF; 2 * 2 * 4],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotUpdateRegion C");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetRectRounded {
                node_id: 5,
                z: 0,
                x: 200.0,
                y: 200.0,
                w: 20.0,
                h: 20.0,
                radius: 4.0,
                rgba: [255, 0, 0, 255],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Rect C");
    bridge
        .handle_guest_message(GuestMessage::End { version: 3 }, &mem, Some(&mut out), now)
        .expect("End C");

    // Unbound slot_id in NodeSetTextureXf fails closed
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 4, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin D");
    let err = bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetTextureXf {
                node_id: 99,
                slot_id: 9999,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                w: 10.0,
                h: 10.0,
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                opacity: 1.0,
                clip: None,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect_err("unbound slot_id must fail");
    assert!(matches!(err, BridgeError::Invalid(_)));

    drop(bridge);
    let _ = server_thread.join();
    let ops = drain_recorded(&rx);

    // Check strictly balanced non-nested OP_SCENE_FRAME_BEGIN / OP_SCENE_FRAME_END across all 3 frames.
    let mut depth = 0i32;
    let mut begins = 0usize;
    let mut ends = 0usize;
    let mut damage_presents = 0usize;
    let mut full_presents = 0usize;
    for m in &ops {
        if m.op == control::OP_SCENE_FRAME_BEGIN {
            depth += 1;
            begins += 1;
            assert_eq!(depth, 1, "nested OP_SCENE_FRAME_BEGIN detected");
        } else if m.op == control::OP_SCENE_FRAME_END {
            depth -= 1;
            ends += 1;
            assert_eq!(depth, 0, "unbalanced OP_SCENE_FRAME_END detected");
        } else if m.op == control::OP_WINDOW_PRESENT_DAMAGE {
            damage_presents += 1;
        } else if m.op == control::OP_WINDOW_PRESENT {
            full_presents += 1;
        }
    }
    assert_eq!(begins, 3);
    assert_eq!(ends, 3);
    assert_eq!(full_presents, 3);
    assert_eq!(
        damage_presents, 0,
        "frames with Scene v2 ops must not scissor to surface damage rect"
    );
}

// ---------------------------------------------------------------------------
// 4. Caps, Cycles, Reparent Depth, Group->Leaf Teardown, NodeClear & WindowClose
// ---------------------------------------------------------------------------

#[test]
fn v2_caps_cycles_reparent_depth_clear_subtree_and_window_destroy_cleanup() {
    // 4a. Unit stress on WindowSceneV2State for exact 16_384 node cap & 4_096 group cap.
    let mut state = WindowSceneV2State::new();
    for id in 1..=(MAX_V2_GROUPS_PER_WINDOW as u32) {
        let (ex, fp) = state.plan_group(id, None).expect("group within cap");
        assert_eq!(ex, None);
        assert_eq!(fp, None);
        state.commit_group(id, id, None, id);
    }
    assert_eq!(state.group_count(), MAX_V2_GROUPS_PER_WINDOW);
    // Updating an existing group at cap succeeds.
    assert!(state.plan_group(1, None).is_ok());
    // Group #4_097 rejected.
    assert!(matches!(
        state.plan_group(MAX_V2_GROUPS_PER_WINDOW as u32 + 1, None),
        Err(BridgeError::Invalid(_))
    ));

    // Fill remaining node slots up to 16_384 with leaves.
    for id in (MAX_V2_GROUPS_PER_WINDOW as u32 + 1)..=(MAX_V2_NODES_PER_WINDOW as u32) {
        assert_eq!(state.plan_leaf(id).expect("leaf within cap"), None);
        state.commit_leaf(id, id, NodeKind::Rect);
    }
    assert_eq!(state.node_count(), MAX_V2_NODES_PER_WINDOW);
    // Updating an existing leaf at cap succeeds.
    assert_eq!(state.plan_leaf(MAX_V2_NODES_PER_WINDOW as u32).unwrap(), Some(MAX_V2_NODES_PER_WINDOW as u32));
    // Replacing an existing leaf with a group at group cap fails!
    assert!(matches!(
        state.plan_group(MAX_V2_NODES_PER_WINDOW as u32, None),
        Err(BridgeError::Invalid(_))
    ));
    // Node #16_385 rejected.
    assert!(matches!(
        state.plan_leaf(MAX_V2_NODES_PER_WINDOW as u32 + 1),
        Err(BridgeError::Invalid(_))
    ));

    // 4b. Depth 32 chain, leaf at depth 32, depth 33 rejection, cycles, reparenting, Group->Leaf teardown.
    let mut tree = WindowSceneV2State::new();
    let mut prev: Option<u32> = None;
    for g in 1..=(MAX_V2_GROUP_DEPTH as u32) {
        let (_, fp) = tree.plan_group(g, prev).expect("depth <= 32");
        assert_eq!(fp, prev);
        tree.commit_group(g, g, prev, 0);
        prev = Some(g);
    }
    // Depth 33 group rejected.
    assert!(matches!(
        tree.plan_group(100, Some(MAX_V2_GROUP_DEPTH as u32)),
        Err(BridgeError::Invalid(_))
    ));
    // Leaf inside depth-32 group IS allowed!
    assert!(tree.plan_leaf(200).is_ok());
    tree.commit_leaf(200, 200, NodeKind::Rect);
    assert!(tree.plan_place(200, Some(MAX_V2_GROUP_DEPTH as u32)).is_ok());
    tree.commit_place(200, Some(MAX_V2_GROUP_DEPTH as u32), 0);

    // Self-parent and indirect cycle rejected via BOTH NodeSetGroup and NodePlace.
    assert!(matches!(tree.plan_group(1, Some(1)), Err(BridgeError::Invalid(_))));
    assert!(matches!(tree.plan_place(1, Some(1)), Err(BridgeError::Invalid(_))));
    assert!(matches!(tree.plan_group(1, Some(3)), Err(BridgeError::Invalid(_))));
    assert!(matches!(tree.plan_place(1, Some(3)), Err(BridgeError::Invalid(_))));

    // Reparenting a 3-deep subtree (500 -> 501 -> 502) under depth-30 group (30 + 3 = 33 > 32) rejected!
    tree.commit_group(500, 500, None, 0);
    tree.commit_group(501, 501, Some(500), 0);
    tree.commit_group(502, 502, Some(501), 0);
    assert!(matches!(
        tree.plan_group(500, Some(30)),
        Err(BridgeError::Invalid(_))
    ));
    assert!(matches!(
        tree.plan_place(500, Some(30)),
        Err(BridgeError::Invalid(_))
    ));
    // Under depth-29 group (29 + 3 = 32) succeeds!
    assert!(tree.plan_place(500, Some(29)).is_ok());

    // NodePlace on unknown node or non-group parent rejected.
    assert!(matches!(tree.plan_place(9999, None), Err(BridgeError::Invalid(_))));
    assert!(matches!(tree.plan_place(500, Some(200)), Err(BridgeError::Invalid(_))));

    // Group -> Leaf replacement removes all descendants (501, 502) and preserves (parent, order)!
    tree.commit_place(500, Some(1), 42);
    let nodes_before = tree.node_count();
    let groups_before = tree.group_count();
    tree.commit_leaf(500, 500, NodeKind::Rect);
    assert_eq!(tree.node_count(), nodes_before - 2);
    assert_eq!(tree.group_count(), groups_before - 3);
    let replaced = tree.get(500).expect("replaced leaf exists");
    assert_eq!(replaced.kind, NodeKind::Rect);
    assert_eq!(replaced.parent, Some(1));
    assert_eq!(replaced.order, 42);
    assert!(tree.get(501).is_none());
    assert!(tree.get(502).is_none());

    // 4c. End-to-end bridge NodeClear subtree teardown & WindowClose cleanup.
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let mem = SliceGuestMemory::default();
    let now = Instant::now();
    let mut out = Vec::new();

    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetGroup {
                node_id: 1,
                parent: None,
                order: 0,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                clip: None,
                opacity: 1.0,
                flags: 0,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("G1");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetGroup {
                node_id: 2,
                parent: Some(1),
                order: 0,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                clip: None,
                opacity: 1.0,
                flags: 0,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("G2");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetRectRounded {
                node_id: 3,
                z: 0,
                x: 0.0,
                y: 0.0,
                w: 10.0,
                h: 10.0,
                radius: 2.0,
                rgba: [255, 0, 0, 255],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("R3");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodePlace {
                node_id: 3,
                parent: Some(2),
                order: 0,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Place R3");
    assert_eq!(bridge.window_scene_counts(1), Some((3, 2)));

    // NodeClear on root group 1 emits ONE OP_SCENE_NODE_CLEAR and clears all 3 nodes / 2 groups.
    bridge
        .handle_guest_message(make_op(SceneOp::NodeClear { node_id: 1 }), &mem, Some(&mut out), now)
        .expect("NodeClear G1");
    assert_eq!(bridge.window_scene_counts(1), Some((0, 0)));

    // Re-add one node, end frame, then WindowClose and verify recreated window starts at (0, 0).
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetRectRounded {
                node_id: 9,
                z: 0,
                x: 0.0,
                y: 0.0,
                w: 5.0,
                h: 5.0,
                radius: 0.0,
                rgba: [0, 255, 0, 255],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("R9");
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .expect("End");
    assert_eq!(bridge.window_scene_counts(1), Some((1, 0)));

    bridge
        .handle_guest_message(GuestMessage::WindowClose { window: 1 }, &mem, Some(&mut out), now)
        .expect("WindowClose");
    assert_eq!(bridge.window_scene_counts(1), None);

    bridge.ensure_window(1, 320, 240).expect("recreate window");
    assert_eq!(bridge.window_scene_counts(1), Some((0, 0)));

    drop(bridge);
    let _ = server_thread.join();
    let ops = drain_recorded(&rx);
    let clears: Vec<SceneNodeClearPayload> = ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_CLEAR)
        .map(|m| decode(&m.payload).expect("SceneNodeClearPayload"))
        .collect();
    assert_eq!(clears.len(), 1);
}

// ---------------------------------------------------------------------------
// 5. Font & Text RPC Lifecycle, Refcounting, Ownership, Caps & Drop Cleanup
// ---------------------------------------------------------------------------

#[test]
fn font_and_text_rpc_lifecycle_ownership_and_caps() {
    let cfg = MockFrescodConfig {
        missing_fonts: vec!["nonexistent-font".to_owned()],
        dedup_fonts: true,
        ..Default::default()
    };
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(cfg);
    let mem = SliceGuestMemory::default();
    let now = Instant::now();
    let mut out = Vec::new();

    // Missing font -> FontReply { font_id: 0 }, NOT counted against cap.
    bridge
        .handle_guest_message(
            GuestMessage::FontOpen(FontOpen {
                req_id: 1,
                name: "nonexistent-font".to_owned(),
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("missing FontOpen");
    let replies = read_all_host_messages(&out);
    out.clear();
    assert!(matches!(
        replies.as_slice(),
        [HostMessage::FontReply(r)] if r.req_id == 1 && r.font_id == 0
    ));
    assert_eq!(bridge.open_font_count(), 0);

    // Open "system-sans" twice (same server font_id returned via dedup).
    for req_id in [2u32, 3u32] {
        bridge
            .handle_guest_message(
                GuestMessage::FontOpen(FontOpen {
                    req_id,
                    name: "system-sans".to_owned(),
                }),
                &mem,
                Some(&mut out),
                now,
            )
            .expect("FontOpen dup");
    }
    let replies = read_all_host_messages(&out);
    out.clear();
    let fid = match replies.as_slice() {
        [HostMessage::FontReply(r1), HostMessage::FontReply(r2)] => {
            assert_eq!(r1.font_id, r2.font_id);
            assert_eq!(r1.units_per_em, 1000);
            assert_eq!(r1.ascent_units, 800);
            assert_eq!(r1.descent_units, -200);
            r1.font_id
        }
        other => panic!("expected 2 FontReply, got {other:?}"),
    };
    assert_eq!(bridge.open_font_count(), 2);

    // Close once -> still owned (refcount 1), TextMeasure & NodeSetTextRun succeed!
    bridge
        .handle_guest_message(GuestMessage::FontClose { font_id: fid }, &mem, Some(&mut out), now)
        .expect("first FontClose");
    assert_eq!(bridge.open_font_count(), 1);

    bridge
        .handle_guest_message(
            GuestMessage::TextMeasure(TextMeasure {
                req_id: 42,
                font_id: fid,
                size_px: 15.0,
                weight: 0, // must normalize to 400!
                text: "Hello".to_owned(),
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("TextMeasure");
    let measure_replies = read_all_host_messages(&out);
    out.clear();
    match measure_replies.as_slice() {
        [HostMessage::TextMeasureReply(r)] => {
            assert_eq!(r.req_id, 42);
            assert!(approx_eq(r.width_px, 5.0 * 15.0 * 0.6, 1e-4));
            assert!(approx_eq(r.ascent_px, 12.0, 1e-4));
            assert!(approx_eq(r.descent_px, -3.0, 1e-4));
        }
        other => panic!("expected TextMeasureReply, got {other:?}"),
    }

    // Close second time -> refcount 0, no longer owned!
    bridge
        .handle_guest_message(GuestMessage::FontClose { font_id: fid }, &mem, Some(&mut out), now)
        .expect("second FontClose");
    assert_eq!(bridge.open_font_count(), 0);

    // Third close, TextMeasure, and NodeSetTextRun with unowned font_id all fail closed!
    assert!(matches!(
        bridge.handle_guest_message(
            GuestMessage::FontClose { font_id: fid },
            &mem,
            Some(&mut out),
            now,
        ),
        Err(BridgeError::Invalid(_))
    ));
    assert!(matches!(
        bridge.handle_guest_message(
            GuestMessage::TextMeasure(TextMeasure {
                req_id: 43,
                font_id: fid,
                size_px: 12.0,
                weight: 400,
                text: "nope".to_owned(),
            }),
            &mem,
            Some(&mut out),
            now,
        ),
        Err(BridgeError::Invalid(_))
    ));
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin");
    assert!(matches!(
        bridge.handle_guest_message(
            make_op(SceneOp::NodeSetTextRun {
                node_id: 1,
                font_id: fid,
                size_px: 12.0,
                weight: 400,
                x: 0.0,
                y: 0.0,
                rgba: [255, 255, 255, 255],
                text: "nope".to_owned(),
            }),
            &mem,
            Some(&mut out),
            now,
        ),
        Err(BridgeError::Invalid(_))
    ));
    assert_eq!(bridge.window_scene_counts(1), Some((0, 0)));

    // Cap enforcement: open 64 fonts, 65th fails BEFORE sending OP_FONT_OPEN.
    let mut opened_ids = Vec::new();
    for i in 0..MAX_V2_FONTS_PER_CONN {
        bridge
            .handle_guest_message(
                GuestMessage::FontOpen(FontOpen {
                    req_id: 100 + i as u32,
                    name: format!("font-{i}"),
                }),
                &mem,
                Some(&mut out),
                now,
            )
            .expect("FontOpen within cap");
        let msgs = read_all_host_messages(&out);
        out.clear();
        if let [HostMessage::FontReply(r)] = msgs.as_slice() {
            opened_ids.push(r.font_id);
        }
    }
    assert_eq!(bridge.open_font_count(), MAX_V2_FONTS_PER_CONN);
    let err = bridge
        .handle_guest_message(
            GuestMessage::FontOpen(FontOpen {
                req_id: 999,
                name: "font-overflow".to_owned(),
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect_err("65th FontOpen must fail closed");
    assert!(matches!(err, BridgeError::Invalid(_)));

    // Close 62 fonts explicitly, leaving 2 open to verify Drop cleans up the remaining 2!
    for &id in &opened_ids[..62] {
        bridge
            .handle_guest_message(GuestMessage::FontClose { font_id: id }, &mem, Some(&mut out), now)
            .expect("close");
    }
    assert_eq!(bridge.open_font_count(), 2);

    drop(bridge);
    let _ = server_thread.join();
    let ops = drain_recorded(&rx);

    // Check TextMeasure weight normalization (0 -> 400) and zero unowned OP_TEXT_MEASURE / OP_TEXT_RUN_INSTALL.
    let measures: Vec<TextMeasurePayload> = ops
        .iter()
        .filter(|m| m.op == control::OP_TEXT_MEASURE)
        .map(|m| decode(&m.payload).expect("TextMeasurePayload"))
        .collect();
    assert_eq!(measures.len(), 1);
    assert_eq!(measures[0].weight, 400);
    assert!(
        !ops.iter().any(|m| m.op == control::OP_TEXT_RUN_INSTALL),
        "unowned NodeSetTextRun must not emit OP_TEXT_RUN_INSTALL"
    );

    // Total OP_FONT_OPEN: 1 missing + 2 dup + 64 cap = 67 (65th cap overflow never hit wire!).
    let font_opens = ops
        .iter()
        .filter(|m| m.op == control::OP_FONT_OPEN)
        .count();
    assert_eq!(font_opens, 67);

    // Total OP_FONT_CLOSE: 2 dup closes + 62 explicit + 2 from Drop = 66 (3rd unowned close never hit wire!).
    let font_closes: Vec<FontClosePayload> = ops
        .iter()
        .filter(|m| m.op == control::OP_FONT_CLOSE)
        .map(|m| decode(&m.payload).expect("FontClosePayload"))
        .collect();
    assert_eq!(font_closes.len(), 66);
}

// ---------------------------------------------------------------------------
// 6. Popups: HiDPI Point Scaling, default_window Restoration, Cascade & Caps
// ---------------------------------------------------------------------------

#[test]
fn popup_lifecycle_hidpi_point_scaling_default_window_and_events() {
    let cfg = MockFrescodConfig {
        scale_milli: 2000, // 2.0x HiDPI
        ..Default::default()
    };
    let (mut bridge, rx, ev_tx, server_thread) = new_test_bridge(cfg);
    let mem = SliceGuestMemory::default();
    let now = Instant::now();
    let mut out = Vec::new();

    // Create parent window 1 (fresco_id = 10) and draw a rect so default_window == 10.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin parent");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetRectRounded {
                node_id: 1,
                z: 0,
                x: 0.0,
                y: 0.0,
                w: 100.0,
                h: 40.0,
                radius: 4.0,
                rgba: [100, 100, 100, 255],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("parent rect");
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .expect("End parent");
    out.clear();
    assert_eq!(bridge.fresco_window_id(1), Some(10));

    // Open popup 100 anchored to parent 1 in parent logical points (§12.5).
    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 100,
                parent_window: 1,
                anchor: [20.0, 40.0, 80.0, 48.0],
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
        .expect("PopupOpen 100");
    assert_eq!(bridge.fresco_window_id(100), Some(11));
    assert_eq!(bridge.popup_count(), 1);

    // Collision checks & unknown parent checks.
    assert!(matches!(
        bridge.handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 1, // collides with parent window
                parent_window: 1,
                anchor: [0.0, 0.0, 10.0, 10.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 40,
                height: 40,
                grab: false,
            }),
            &mem,
            Some(&mut out),
            now,
        ),
        Err(BridgeError::Invalid(_))
    ));
    assert!(matches!(
        bridge.handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 100, // collides with existing popup
                parent_window: 1,
                anchor: [0.0, 0.0, 10.0, 10.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 40,
                height: 40,
                grab: false,
            }),
            &mem,
            Some(&mut out),
            now,
        ),
        Err(BridgeError::Invalid(_))
    ));
    assert!(matches!(
        bridge.handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 102,
                parent_window: 999, // unknown parent
                anchor: [0.0, 0.0, 10.0, 10.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 40,
                height: 40,
                grab: false,
            }),
            &mem,
            Some(&mut out),
            now,
        ),
        Err(BridgeError::Invalid(_))
    ));

    // Reposition popup 100 in parent logical points (§12.5).
    bridge
        .handle_guest_message(
            GuestMessage::PopupPlace(PopupPlace {
                popup_id: 100,
                anchor: [30.0, 50.0, 80.0, 48.0],
                side: popup_side::RIGHT,
                align: popup_align::CENTER,
                width: 200,
                height: 100,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("PopupPlace 100");

    // Draw into popup 100 (must route with flags == 11, NOT create a new window, and restore default_window == 10).
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(100, 1, FEATURE_SCENE_V2 | FEATURE_POPUPS)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin popup");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetRectRounded {
                node_id: 1,
                z: 0,
                x: 0.0,
                y: 0.0,
                w: 200.0,
                h: 100.0,
                radius: 8.0,
                rgba: [240, 240, 240, 255],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("popup rect");
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .expect("End popup");
    out.clear();

    // Popup frame error must STILL restore default_window to parent (10)!
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(100, 2, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin popup err");
    assert!(matches!(
        bridge.handle_guest_message(
            make_op(SceneOp::NodeSetTextureXf {
                node_id: 5,
                slot_id: 777,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                w: 10.0,
                h: 10.0,
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                opacity: 1.0,
                clip: None,
            }),
            &mem,
            Some(&mut out),
            now,
        ),
        Err(BridgeError::Invalid(_))
    ));
    // Subsequent parent frame succeeds cleanly and routes to parent (flags == 10).
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 2, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin parent after popup err");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetRectRounded {
                node_id: 2,
                z: 0,
                x: 1.0,
                y: 1.0,
                w: 10.0,
                h: 10.0,
                radius: 0.0,
                rgba: [10, 20, 30, 255],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("parent rect 2");
    bridge
        .handle_guest_message(GuestMessage::End { version: 2 }, &mem, Some(&mut out), now)
        .expect("End parent 2");
    out.clear();

    // Cascading child popup 101 (parent = popup 100) -> fresco_id = 12.
    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 101,
                parent_window: 100,
                anchor: [10.0, 10.0, 40.0, 20.0],
                side: popup_side::RIGHT,
                align: popup_align::START,
                width: 120,
                height: 80,
                grab: false,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("PopupOpen child 101");
    assert_eq!(bridge.popup_count(), 2);

    // Inject popup input events, EV_POPUP_PLACED, and EV_POPUP_DISMISSED from mock frescod.
    ev_tx
        .send(vec![
            (
                control::EV_POPUP_PLACED,
                encode(&PopupPlacedEvent {
                    window_id: 11,
                    x: 15.0,
                    y: 25.0,
                    width: 100.0,
                    height: 50.0,
                    side: popup_side::BELOW,
                })
                .expect("encode PopupPlaced"),
            ),
            (
                control::EV_INPUT_POINTER_MOTION,
                encode(&InputPointerMotionEvent {
                    window_id: 11,
                    x: 12.0,
                    y: 18.0,
                })
                .expect("encode motion"),
            ),
            (
                control::EV_INPUT_POINTER_BUTTON,
                encode(&InputPointerButtonEvent {
                    window_id: 11,
                    x: 12.0,
                    y: 18.0,
                    button: 1,
                    pressed: true,
                    modifiers: 0,
                    activation: [0; 16],
                })
                .expect("encode button"),
            ),
            (
                control::EV_INPUT_KEY,
                encode(&InputKeyEvent {
                    window_id: 11,
                    hid_usage: 0x28,
                    pressed: true,
                    modifiers: 0,
                    activation: [0; 16],
                    repeat: false,
                })
                .expect("encode key"),
            ),
            (
                control::EV_WINDOW_FOCUS_CHANGED,
                encode(&WindowFocusChangedEvent {
                    window_id: 11,
                    gained: true,
                    cause: focus_cause::KEYBOARD,
                })
                .expect("encode focus"),
            ),
            (
                control::EV_POPUP_DISMISSED,
                encode(&PopupDismissedEvent {
                    window_id: 11,
                    reason: popup_dismiss::PRESS_OUTSIDE,
                })
                .expect("encode PopupDismissed"),
            ),
        ])
        .expect("send events");

    let mut polled = 0usize;
    for _ in 0..50 {
        polled += bridge
            .poll_fresco_events(&mut out, now)
            .expect("poll_fresco_events");
        if polled >= 6 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(polled, 6);
    assert_eq!(
        bridge.popup_count(),
        0,
        "PopupDismissed on 100 must destroy both 100 and child 101"
    );

    let host_msgs = read_all_host_messages(&out);
    out.clear();
    assert_eq!(
        host_msgs[0],
        HostMessage::PopupEvent(PopupEvent::Placed {
            popup_id: 100,
            x: 15.0,
            y: 25.0,
            width: 100.0,
            height: 50.0,
            side: popup_side::BELOW,
        })
    );
    assert!(matches!(
        host_msgs[1],
        HostMessage::Input(InputEvent::Motion { window: 100, x, y })
            if approx_eq(x, 24.0, 1e-3) && approx_eq(y, 36.0, 1e-3)
    ));
    assert!(matches!(
        host_msgs[3],
        HostMessage::Input(InputEvent::Button {
            window: 100,
            button: 1,
            pressed: true
        })
    ));
    assert!(matches!(
        host_msgs[4],
        HostMessage::Input(InputEvent::Key {
            window: 100,
            usage: 0x28,
            pressed: true,
            modifiers: 0
        })
    ));
    assert!(matches!(
        host_msgs[5],
        HostMessage::Input(InputEvent::Focus {
            window: 100,
            focused: true,
            cause: focus_cause::KEYBOARD
        })
    ));
    assert_eq!(
        host_msgs[6],
        HostMessage::PopupEvent(PopupEvent::Dismissed {
            popup_id: 100,
            reason: popup_dismiss::PRESS_OUTSIDE,
        })
    );

    // PopupClose on already-dismissed popup is idempotent Ok(None); on top-level window 1 is Err!
    bridge
        .handle_guest_message(GuestMessage::PopupClose { popup_id: 100 }, &mem, Some(&mut out), now)
        .expect("idempotent PopupClose");
    assert!(matches!(
        bridge.handle_guest_message(
            GuestMessage::PopupClose { popup_id: 1 },
            &mem,
            Some(&mut out),
            now,
        ),
        Err(BridgeError::Invalid(_))
    ));

    // Cap enforcement: open 16 popups, 17th fails, WindowClose on parent destroys all 16!
    for i in 0..MAX_V2_POPUPS_PER_CONN {
        bridge
            .handle_guest_message(
                GuestMessage::PopupOpen(PopupOpen {
                    popup_id: 200 + i as u32,
                    parent_window: 1,
                    anchor: [10.0, 10.0, 20.0, 20.0],
                    side: popup_side::BELOW,
                    align: popup_align::START,
                    width: 80,
                    height: 60,
                    grab: false,
                }),
                &mem,
                Some(&mut out),
                now,
            )
            .expect("PopupOpen within cap");
    }
    assert_eq!(bridge.popup_count(), MAX_V2_POPUPS_PER_CONN);
    assert!(matches!(
        bridge.handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 999,
                parent_window: 1,
                anchor: [10.0, 10.0, 20.0, 20.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 80,
                height: 60,
                grab: false,
            }),
            &mem,
            Some(&mut out),
            now,
        ),
        Err(BridgeError::Invalid(_))
    ));

    bridge
        .handle_guest_message(GuestMessage::WindowClose { window: 1 }, &mem, Some(&mut out), now)
        .expect("WindowClose parent");
    assert_eq!(bridge.popup_count(), 0);

    drop(bridge);
    let _ = server_thread.join();
    let ops = drain_recorded(&rx);

    // Check OP_POPUP_CREATE preserves parent logical points verbatim at 2.0x HiDPI (§12.5).
    let popup_creates: Vec<PopupCreatePayload> = ops
        .iter()
        .filter(|m| m.op == control::OP_POPUP_CREATE)
        .map(|m| decode(&m.payload).expect("PopupCreatePayload"))
        .collect();
    assert_eq!(popup_creates[0].parent, 10);
    assert_eq!(popup_creates[0].anchor, [20.0, 40.0, 80.0, 48.0]);
    assert_eq!(popup_creates[0].width, 240);
    assert_eq!(popup_creates[0].height, 160);
    assert!(popup_creates[0].grab);

    // Check OP_POPUP_PLACE preserves parent logical points verbatim at 2.0x HiDPI (§12.5).
    let popup_places: Vec<PopupPlacePayload> = ops
        .iter()
        .filter(|m| m.op == control::OP_POPUP_PLACE)
        .map(|m| decode(&m.payload).expect("PopupPlacePayload"))
        .collect();
    assert_eq!(popup_places.len(), 1);
    assert_eq!(popup_places[0].window_id, 11);
    assert_eq!(popup_places[0].anchor, [30.0, 50.0, 80.0, 48.0]);
    assert_eq!(popup_places[0].width, 200);
    assert_eq!(popup_places[0].height, 100);

    // Check popup frame routed with flags == 11 and subsequent parent frame routed with flags == 10!
    let frame_begins: Vec<u16> = ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_FRAME_BEGIN)
        .map(|m| m.flags)
        .collect();
    assert_eq!(frame_begins, vec![10, 11, 10]);

    let presents: Vec<u32> = ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT)
        .map(|m| decode::<WindowPresentPayload>(&m.payload).expect("present").window_id)
        .collect();
    assert_eq!(presents, vec![10, 11, 10]);

    // Check OP_WINDOW_DESTROY emitted for child popup 12 BEFORE parent popup 11 on PopupDismissed!
    let destroys: Vec<u32> = ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_DESTROY)
        .map(|m| decode::<WindowDestroyPayload>(&m.payload).expect("destroy").window_id)
        .collect();
    let idx_12 = destroys.iter().position(|&id| id == 12).expect("destroy 12");
    let idx_11 = destroys.iter().position(|&id| id == 11).expect("destroy 11");
    assert!(idx_12 < idx_11, "child popup 12 must be destroyed before parent popup 11");
    // Plus 16 popups + parent 10 on WindowClose = 19 total destroys.
    assert_eq!(destroys.len(), 19);
}

// ---------------------------------------------------------------------------
// 7. Appearance: Initial Push, Live Update, force_light_only & serve_fen1_stream_v2
// ---------------------------------------------------------------------------

#[test]
fn appearance_initial_live_force_light_only_and_host_features() {
    let dark_cfg = MockFrescodConfig {
        initial_appearance: AppearancePayload {
            scheme: appearance_scheme::DARK,
            high_contrast: true,
            accent: 3,
            text_size_milli: 1150,
        },
        ..Default::default()
    };

    // 7a. Follow-system mode: initial Dark + live switch to Light.
    let (mut bridge, _rx, ev_tx, server_thread) = new_test_bridge(dark_cfg.clone());
    let mut out = Vec::new();
    let expected_features = FEATURE_SCENE_V2
        | FEATURE_APPEARANCE
        | FEATURE_POPUPS
        | FEATURE_TEXTURE_PERSP
        | FEATURE_GLYPH_RUN;
    assert_eq!(bridge.advertised_host_features(), expected_features);

    let initial = bridge
        .push_initial_appearance(&mut out)
        .expect("push_initial_appearance");
    assert_eq!(initial.scheme, appearance_scheme::DARK);
    assert!(initial.high_contrast);
    assert_eq!(initial.accent, 3);
    assert_eq!(initial.text_size_milli, 1150);
    assert_eq!(initial.host_features, expected_features);

    ev_tx
        .send(vec![(
            control::EV_APPEARANCE_CHANGED,
            encode(&AppearancePayload {
                scheme: appearance_scheme::LIGHT,
                high_contrast: false,
                accent: 1,
                text_size_milli: 1300,
            })
            .expect("encode AppearancePayload"),
        )])
        .expect("send EV_APPEARANCE_CHANGED");

    let mut polled = 0usize;
    for _ in 0..50 {
        polled += bridge
            .poll_fresco_events(&mut out, Instant::now())
            .expect("poll");
        if polled >= 1 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(polled, 1);

    let msgs = read_all_host_messages(&out);
    assert_eq!(msgs.len(), 2);
    assert!(matches!(
        msgs[0],
        HostMessage::Appearance(a)
            if a.scheme == appearance_scheme::DARK
                && a.high_contrast
                && a.accent == 3
                && a.text_size_milli == 1150
                && a.host_features == expected_features
    ));
    assert!(matches!(
        msgs[1],
        HostMessage::Appearance(a)
            if a.scheme == appearance_scheme::LIGHT
                && !a.high_contrast
                && a.accent == 1
                && a.text_size_milli == 1300
                && a.host_features == expected_features
    ));
    drop(bridge);
    let _ = server_thread.join();

    // 7b. force_light_only mode clamps BOTH initial Dark and live EV_APPEARANCE_CHANGED(Dark) to Light.
    let (bridge_raw, _rx2, ev_tx2, server_thread2) = new_test_bridge(dark_cfg.clone());
    let mut bridge = bridge_raw.with_force_light_only(true);
    assert!(bridge.force_light_only());
    let mut out2 = Vec::new();
    let initial_clamped = bridge
        .push_initial_appearance(&mut out2)
        .expect("push_initial_appearance clamped");
    assert_eq!(initial_clamped.scheme, appearance_scheme::LIGHT);
    assert!(initial_clamped.high_contrast);
    assert_eq!(initial_clamped.accent, 3);
    assert_eq!(initial_clamped.text_size_milli, 1150);

    ev_tx2
        .send(vec![(
            control::EV_APPEARANCE_CHANGED,
            encode(&AppearancePayload {
                scheme: appearance_scheme::DARK,
                high_contrast: true,
                accent: 5,
                text_size_milli: 1200,
            })
            .expect("encode Dark"),
        )])
        .expect("send Dark");
    let mut polled2 = 0usize;
    for _ in 0..50 {
        polled2 += bridge
            .poll_fresco_events(&mut out2, Instant::now())
            .expect("poll");
        if polled2 >= 1 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(polled2, 1);
    let msgs2 = read_all_host_messages(&out2);
    assert_eq!(msgs2.len(), 2);
    assert!(matches!(
        msgs2[1],
        HostMessage::Appearance(a)
            if a.scheme == appearance_scheme::LIGHT
                && a.high_contrast
                && a.accent == 5
                && a.text_size_milli == 1200
    ));
    drop(bridge);
    let _ = server_thread2.join();

    // 7c. serve_fen1_stream_v2 pushes initial TAG_APPEARANCE before handling guest frames.
    let (mut bridge3, _rx3, _ev_tx3, server_thread3) = new_test_bridge(dark_cfg);
    let mut guest_stream = Vec::new();
    WindowHeader {
        window: 1,
        epoch: 1,
    }
    .write_to(&mut guest_stream)
    .expect("write hdr");
    GuestMessage::Begin(frame_begin(1, 1, FEATURE_SCENE_V2))
        .write_to(&mut guest_stream)
        .expect("write begin");
    GuestMessage::End { version: 1 }
        .write_to(&mut guest_stream)
        .expect("write end");
    GuestMessage::WindowClose { window: 1 }
        .write_to(&mut guest_stream)
        .expect("write close");

    let mut reader = Cursor::new(guest_stream);
    let mut writer = Vec::new();
    let count = bridge3
        .serve_fen1_stream_v2(&mut reader, &mut writer, &SliceGuestMemory::default())
        .expect("serve_fen1_stream_v2");
    assert_eq!(count, 3);
    let stream_msgs = read_all_host_messages(&writer);
    assert!(matches!(
        stream_msgs.as_slice(),
        [
            HostMessage::Appearance(a),
            HostMessage::Ack(Ack::Holds { window: 1, epoch: 1, version: 1 })
        ] if a.scheme == appearance_scheme::DARK
    ));
    drop(bridge3);
    let _ = server_thread3.join();
}

// ---------------------------------------------------------------------------
// 8. AppMenu Hook Integration (No-Client Fallback + Live Mock Forum Socket)
// ---------------------------------------------------------------------------

fn read_forum_frame(stream: &mut UnixStream) -> ToStatus {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).expect("read forum len");
    let len = u32::from_le_bytes(len_buf) as usize;
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).expect("read forum body");
    forum_ctl::decode(&body).expect("decode ToStatus")
}

fn write_forum_frame(stream: &mut UnixStream, msg: &FromStatus) {
    let body = forum_ctl::encode(msg).expect("encode FromStatus");
    let len = u32::try_from(body.len()).expect("len u32");
    stream.write_all(&len.to_le_bytes()).expect("write len");
    stream.write_all(&body).expect("write body");
    stream.flush().expect("flush");
}

#[test]
fn app_menu_hook_integration_safe_with_concurrent_t2_stub() {
    let mem = SliceGuestMemory::default();
    let now = Instant::now();

    let sample_menu = AppMenuMessage {
        window: 1,
        app_name: "7-Zip".to_owned(),
        sections: vec![AppMenuSection {
            title: "File".to_owned(),
            items: vec![
                AppMenuItem::Action {
                    label: "Open".to_owned(),
                    enabled: true,
                },
                AppMenuItem::Separator,
                AppMenuItem::Check {
                    label: "Show Hidden".to_owned(),
                    enabled: true,
                    checked: true,
                },
            ],
        }],
    };
    let clear_menu = AppMenuMessage {
        window: 1,
        app_name: "7-Zip".to_owned(),
        sections: Vec::new(),
    };

    // 8a. Unconditional no-ForumMenuClient fallback assertions.
    let (mut bridge, _rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    assert!(!bridge.has_forum_menu());
    assert_eq!(bridge.advertised_host_features() & FEATURE_APP_MENU, 0);
    let mut out = Vec::new();
    bridge
        .handle_guest_message(
            GuestMessage::AppMenu(sample_menu.clone()),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("AppMenu without client must succeed as graceful no-op");
    bridge
        .handle_guest_message(
            GuestMessage::AppMenu(clear_menu.clone()),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("empty AppMenu without client must succeed");
    assert_eq!(bridge.poll_forum_menu_events(&mut out).expect("poll"), 0);
    assert!(out.is_empty());
    drop(bridge);
    let _ = server_thread.join();

    // 8b. Live mock forum-status UnixListener integration (executes when ForumMenuClient connects).
    let dir = tempfile::tempdir().expect("tempdir");
    let sock_path = dir.path().join("forum-status.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind forum sock");
    let (srv_tx, srv_rx) = mpsc::channel::<ToStatus>();
    let srv_thread = thread::spawn(move || {
        if let Ok((mut conn, _)) = listener.accept() {
            let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
            // 1. Expect SetAppMenu, then send AppMenuPicked { menu: 1, index: 2 }.
            let m1 = read_forum_frame(&mut conn);
            let _ = srv_tx.send(m1);
            write_forum_frame(&mut conn, &FromStatus::AppMenuPicked { menu: 1, index: 2 });
            // 2. Expect ClearAppMenu, then send Denied to test graceful degradation!
            let m2 = read_forum_frame(&mut conn);
            let _ = srv_tx.send(m2);
            write_forum_frame(
                &mut conn,
                &FromStatus::Denied {
                    message: "not focused".to_owned(),
                },
            );
        }
    });

    if let Some(client) = ForumMenuClient::try_connect_path(&sock_path) {
        let (bridge_raw, _rx2, _ev_tx2, frescod_thread) =
            new_test_bridge(MockFrescodConfig::default());
        let mut bridge = bridge_raw.with_forum_menu(client);
        assert!(bridge.has_forum_menu());
        assert_ne!(bridge.advertised_host_features() & FEATURE_APP_MENU, 0);

        let mut guest_out = Vec::new();
        let initial = bridge
            .push_initial_appearance(&mut guest_out)
            .expect("push initial appearance");
        assert_ne!(initial.host_features & FEATURE_APP_MENU, 0);
        guest_out.clear();

        // Publish menu -> server receives ToStatus::SetAppMenu.
        bridge
            .handle_guest_message(
                GuestMessage::AppMenu(sample_menu),
                &mem,
                Some(&mut guest_out),
                now,
            )
            .expect("AppMenu set");
        let got1 = srv_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("recv SetAppMenu");
        assert!(matches!(
            got1,
            ToStatus::SetAppMenu { ref app_name, ref menus }
                if app_name == "7-Zip" && menus.len() == 1 && menus[0].title == "File"
        ));

        // Poll pick -> guest receives HostMessage::AppMenuPicked { window: 1, menu: 1, index: 2 }.
        let mut picked = 0usize;
        for _ in 0..50 {
            picked += bridge
                .poll_fresco_events(&mut guest_out, now)
                .expect("poll picks");
            if picked >= 1 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(picked, 1);
        assert_eq!(
            read_all_host_messages(&guest_out),
            vec![HostMessage::AppMenuPicked(AppMenuPicked {
                window: 1,
                menu: 1,
                index: 2,
            })]
        );
        guest_out.clear();

        // Clear menu -> server receives ToStatus::ClearAppMenu and replies FromStatus::Denied.
        bridge
            .handle_guest_message(
                GuestMessage::AppMenu(clear_menu),
                &mem,
                Some(&mut guest_out),
                now,
            )
            .expect("AppMenu clear");
        let got2 = srv_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("recv ClearAppMenu");
        assert!(matches!(got2, ToStatus::ClearAppMenu));

        // Poll Denied -> bridge detaches client and re-emits Appearance WITHOUT FEATURE_APP_MENU!
        for _ in 0..50 {
            let _ = bridge.poll_forum_menu_events(&mut guest_out).expect("poll");
            if !bridge.has_forum_menu() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!bridge.has_forum_menu());
        assert_eq!(bridge.advertised_host_features() & FEATURE_APP_MENU, 0);
        let degraded_msgs = read_all_host_messages(&guest_out);
        assert!(matches!(
            degraded_msgs.as_slice(),
            [HostMessage::Appearance(a)] if (a.host_features & FEATURE_APP_MENU) == 0
        ));

        drop(bridge);
        let _ = frescod_thread.join();
    } else {
        // Connect once to unblock accept() cleanly if stub returned None.
        let _ = UnixStream::connect(&sock_path);
    }
    let _ = srv_thread.join();
}

// ---------------------------------------------------------------------------
// 9. FocusChanged Cause Forwarding End-to-End (6 B legacy vs 7 B v2 wire)
// ---------------------------------------------------------------------------

#[test]
fn focus_changed_cause_forwarding_end_to_end() {
    let (mut bridge, _rx, ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let fwin = bridge.ensure_window(1, 640, 480).expect("ensure_window");

    let input_causes: &[(bool, u8, u8)] = &[
        (true, focus_cause::UNKNOWN, focus_cause::UNKNOWN),
        (true, focus_cause::POINTER, focus_cause::POINTER),
        (true, focus_cause::KEYBOARD, focus_cause::KEYBOARD),
        (true, focus_cause::PROGRAM, focus_cause::PROGRAM),
        (false, focus_cause::REMOTE, focus_cause::REMOTE),
        (true, 99, focus_cause::UNKNOWN), // out-of-range clamped to UNKNOWN
    ];

    let batch: Vec<(u16, Vec<u8>)> = input_causes
        .iter()
        .map(|&(gained, cause, _)| {
            (
                control::EV_WINDOW_FOCUS_CHANGED,
                encode(&WindowFocusChangedEvent {
                    window_id: fwin,
                    gained,
                    cause,
                })
                .expect("encode focus"),
            )
        })
        .collect();
    ev_tx.send(batch).expect("send focus batch");

    let mut out = Vec::new();
    let mut polled = 0usize;
    for _ in 0..50 {
        polled += bridge
            .poll_fresco_events(&mut out, Instant::now())
            .expect("poll");
        if polled >= input_causes.len() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(polled, input_causes.len());

    // Verify both wire record lengths (6 B body for cause==0, 7 B body for cause in 1..=4) and decoded values.
    let mut raw_cur = Cursor::new(&out);
    let mut decoded = Vec::new();
    let mut body_lens = Vec::new();
    while let Some(rec) = peregrinus_wire::try_read_record(&mut raw_cur).expect("try_read_record") {
        body_lens.push(rec.body.len());
        decoded.push(HostMessage::decode_record(rec).expect("decode HostMessage"));
    }
    assert_eq!(body_lens, vec![6, 7, 7, 7, 7, 6]);
    for (msg, &(gained, _, expected_cause)) in decoded.iter().zip(input_causes.iter()) {
        assert_eq!(
            *msg,
            HostMessage::Input(InputEvent::Focus {
                window: 1,
                focused: gained,
                cause: expected_cause,
            })
        );
    }

    drop(bridge);
    let _ = server_thread.join();
}

// ---------------------------------------------------------------------------
// 10. Tiled TextureXf UV Band Remapping, Resized Scale Propagation & Zero-Font Drop
// ---------------------------------------------------------------------------

#[test]
fn tiled_texture_xf_uv_remapping_popup_scale_propagation_and_zero_font_drop() {
    let cfg = MockFrescodConfig {
        scale_milli: 2000,
        ..Default::default()
    };
    let (mut bridge, rx, ev_tx, server_thread) = new_test_bridge(cfg);
    let mem = SliceGuestMemory::default();
    let now = Instant::now();
    let mut out = Vec::new();

    // Create parent window 1 + popup 100 at 2.0x scale.
    bridge.ensure_window(1, 640, 480).expect("ensure_window");
    let fwin = bridge.fresco_window_id(1).expect("fwin");
    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 100,
                parent_window: 1,
                anchor: [20.0, 40.0, 80.0, 40.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 200,
                height: 100,
                grab: false,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("PopupOpen");

    // Parent receives Resized with new scale 1.5x (1500 milli) -> must propagate to popup 100!
    ev_tx
        .send(vec![(
            control::EV_WINDOW_RESIZED,
            encode(&fresco_protocol::WindowResizedEvent {
                window_id: fwin,
                width: 640.0,
                height: 480.0,
                scale_milli: 1500,
                buffer_width: 960,
                buffer_height: 720,
            })
            .expect("encode Resized"),
        )])
        .expect("send Resized");
    let mut polled = 0usize;
    for _ in 0..50 {
        polled += bridge
            .poll_fresco_events(&mut out, now)
            .expect("poll Resized");
        if polled >= 1 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(polled, 1);
    out.clear();

    // Positively verify propagate_scale_to_descendant_popups(1500): pointer motion on popup 100
    // (fresco_id 11) must now scale logical (10, 20) -> device px (15, 30) at 1.5x!
    let fpopup = bridge.fresco_window_id(100).expect("fpopup");
    ev_tx
        .send(vec![(
            control::EV_INPUT_POINTER_MOTION,
            encode(&InputPointerMotionEvent {
                window_id: fpopup,
                x: 10.0,
                y: 20.0,
            })
            .expect("encode popup motion"),
        )])
        .expect("send popup motion");
    let mut motion_polled = 0usize;
    for _ in 0..50 {
        motion_polled += bridge
            .poll_fresco_events(&mut out, now)
            .expect("poll popup motion");
        if motion_polled >= 1 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(motion_polled, 1);
    let motion_msgs = read_all_host_messages(&out);
    out.clear();
    assert!(
        matches!(
            motion_msgs.as_slice(),
            [HostMessage::Input(InputEvent::Motion { window: 100, x, y })]
                if approx_eq(*x, 15.0, 1e-3) && approx_eq(*y, 30.0, 1e-3)
        ),
        "expected popup pointer motion scaled by propagated 1.5x factor to (15, 30), got {motion_msgs:?}"
    );

    // PopupPlace forwards parent logical points verbatim at 1.5x (§12.5).
    bridge
        .handle_guest_message(
            GuestMessage::PopupPlace(PopupPlace {
                popup_id: 100,
                anchor: [15.0, 30.0, 60.0, 30.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 150,
                height: 90,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("PopupPlace at 1.5x");

    // Upload a >16 MiB tiled surface (2560 x 2048 = 20 MiB -> 2 horizontal bands) via ShmSurface.
    let width = 2560u32;
    let height = 2048u32;
    let tiled_mem = SliceGuestMemory {
        bytes: vec![0x77u8; (width as usize) * (height as usize) * 4],
    };
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, FEATURE_SCENE_V2)),
            &tiled_mem,
            Some(&mut out),
            now,
        )
        .expect("Begin tiled");
    bridge
        .handle_guest_message(
            GuestMessage::ShmSurface(peregrinus_wire::ShmSurfaceDesc {
                slot_id: 7,
                width,
                height,
                stride: width * 4,
                format: PixelFormat::Rgba8,
                dmg_x: 0,
                dmg_y: 0,
                dmg_w: width,
                dmg_h: height,
                segments: vec![peregrinus_wire::GuestSgSeg {
                    gpa: 0,
                    len: width * height * 4,
                }],
            }),
            &tiled_mem,
            Some(&mut out),
            now,
        )
        .expect("ShmSurface tiled");

    // Band 0 UV slice [0.0, 0.0, 1.0, 0.25] succeeds and remaps inside band 0.
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetTextureXf {
                node_id: 10,
                slot_id: 7,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                w: 100.0,
                h: 100.0,
                uv_rect: [0.0, 0.0, 1.0, 0.25],
                opacity: 1.0,
                clip: None,
            }),
            &tiled_mem,
            Some(&mut out),
            now,
        )
        .expect("TextureXf inside band 0");

    // Band 1 UV slice [0.0, 0.8, 1.0, 1.0] succeeds and remaps inside band 1.
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetTextureXf {
                node_id: 11,
                slot_id: 7,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 100.0],
                w: 100.0,
                h: 100.0,
                uv_rect: [0.0, 0.8, 1.0, 1.0],
                opacity: 1.0,
                clip: None,
            }),
            &tiled_mem,
            Some(&mut out),
            now,
        )
        .expect("TextureXf inside band 1");

    // UV slice spanning band 0..band 1 [0.0, 0.1, 1.0, 0.9] MUST fail closed!
    let span_err = bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetTextureXf {
                node_id: 12,
                slot_id: 7,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                w: 100.0,
                h: 100.0,
                uv_rect: [0.0, 0.1, 1.0, 0.9],
                opacity: 1.0,
                clip: None,
            }),
            &tiled_mem,
            Some(&mut out),
            now,
        )
        .expect_err("multi-band spanning UV must fail closed");
    assert!(matches!(span_err, BridgeError::Invalid(_)));

    // Drop bridge with zero open fonts -> must send ZERO OP_FONT_CLOSE!
    assert_eq!(bridge.open_font_count(), 0);
    drop(bridge);
    let _ = server_thread.join();
    let ops = drain_recorded(&rx);

    assert!(
        !ops.iter().any(|m| m.op == control::OP_FONT_CLOSE),
        "Drop with zero open fonts must not emit OP_FONT_CLOSE"
    );

    let places: Vec<PopupPlacePayload> = ops
        .iter()
        .filter(|m| m.op == control::OP_POPUP_PLACE)
        .map(|m| decode(&m.payload).expect("PopupPlacePayload"))
        .collect();
    assert_eq!(places.len(), 1);
    assert_eq!(places[0].anchor, [15.0, 30.0, 60.0, 30.0]);
    assert_eq!(places[0].width, 150);
    assert_eq!(places[0].height, 90);

    let tex_xfs: Vec<TextureXfParams> = ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .map(|m| decode::<SceneNodeSetPayload>(&m.payload).expect("SceneNodeSetPayload"))
        .filter(|ns| ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE_XF)
        .map(|ns| decode(&ns.params).expect("TextureXfParams"))
        .collect();
    assert_eq!(tex_xfs.len(), 2);
    assert_ne!(
        tex_xfs[0].slot_id, tex_xfs[1].slot_id,
        "band 0 and band 1 slices must resolve to distinct Fresco band slot IDs"
    );
    assert!(tex_xfs[0].uv_rect[1] >= 0.0 && tex_xfs[0].uv_rect[3] <= 1.0);
    assert!(tex_xfs[1].uv_rect[1] >= 0.0 && tex_xfs[1].uv_rect[3] <= 1.0);
}

// ---------------------------------------------------------------------------
// 11. M1 Iteration 2 Regression Tests
// ---------------------------------------------------------------------------

#[test]
fn hybrid_slot_update_region_plus_node_set_surface_emits_full_present() {
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let mem = SliceGuestMemory::default();
    let now = Instant::now();
    let mut out = Vec::new();

    // Frame 1: install 32x32 RGBA8 slot in a FEATURE_SCENE_V2 frame (no auto texture node).
    let full_rgba = vec![0x44u8; 32 * 32 * 4];
    let full_sha: [u8; 32] = Sha256::digest(&full_rgba).into();
    bridge
        .handle_guest_message(GuestMessage::Blob(full_rgba), &mem, Some(&mut out), now)
        .expect("Blob full");
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 1");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotSetBlob {
                slot_id: 1,
                width: 32,
                height: 32,
                format: PixelFormat::Rgba8,
                sha256: full_sha,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotSetBlob");
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .expect("End frame 1");

    // Wait for Frame 1's present to arrive and drain Frame 1 ops so we assert
    // strictly on Frame 2's hybrid SlotUpdateRegion + NodeSetSurface behavior.
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_f1_present = false;
    while Instant::now() < deadline && !saw_f1_present {
        for item in drain_recorded(&rx) {
            if item.op == control::OP_WINDOW_PRESENT
                || item.op == control::OP_WINDOW_PRESENT_DAMAGE
            {
                saw_f1_present = true;
            }
        }
        if !saw_f1_present {
            thread::sleep(Duration::from_millis(5));
        }
    }
    assert!(saw_f1_present, "frame 1 must present");

    // Frame 2: combine SlotUpdateRegion(8x8) + explicit NodeSetSurface(32x32).
    // Must emit full OP_WINDOW_PRESENT, NOT scissored OP_WINDOW_PRESENT_DAMAGE(8x8).
    let patch_rgba = vec![0xAAu8; 8 * 8 * 4];
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 2, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 2");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotUpdateRegion {
                slot_id: 1,
                x: 0,
                y: 0,
                width: 8,
                height: 8,
                format: PixelFormat::Rgba8,
                pixels: patch_rgba,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotUpdateRegion");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetSurface {
                node_id: 50,
                z: 0,
                x: 0,
                y: 0,
                width: 32,
                height: 32,
                slot_id: 1,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetSurface");
    bridge
        .handle_guest_message(GuestMessage::End { version: 2 }, &mem, Some(&mut out), now)
        .expect("End frame 2");

    drop(bridge);
    let _ = server_thread.join();
    let ops = drain_recorded(&rx);

    let full_presents = ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT)
        .count();
    let dmg_presents = ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE)
        .count();
    let region_updates = ops
        .iter()
        .filter(|m| m.op == control::OP_SLOT_UPDATE_REGION)
        .count();
    let texture_nodes = ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .map(|m| decode::<SceneNodeSetPayload>(&m.payload).expect("SceneNodeSetPayload"))
        .filter(|ns| ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE)
        .count();

    assert_eq!(region_updates, 1);
    assert_eq!(texture_nodes, 1);
    assert_eq!(
        dmg_presents, 0,
        "hybrid SlotUpdateRegion + NodeSetSurface must not emit scissored OP_WINDOW_PRESENT_DAMAGE"
    );
    assert_eq!(
        full_presents, 1,
        "hybrid SlotUpdateRegion + NodeSetSurface must emit full OP_WINDOW_PRESENT"
    );
}

#[test]
fn window_close_mid_frame_with_child_popup_closes_frame_before_destroy() {
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let mem = SliceGuestMemory::default();
    let now = Instant::now();
    let mut out = Vec::new();

    bridge.ensure_window(1, 640, 480).expect("ensure parent");
    let fparent = bridge.fresco_window_id(1).expect("fparent");
    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 100,
                parent_window: 1,
                anchor: [10.0, 20.0, 40.0, 20.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 120,
                height: 80,
                grab: true,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("PopupOpen");
    let fpopup = bridge.fresco_window_id(100).expect("fpopup");

    // Open corked scene frame on parent window 1, then close parent mid-frame.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin parent");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetRectRounded {
                node_id: 1,
                z: 0,
                x: 0.0,
                y: 0.0,
                w: 100.0,
                h: 40.0,
                radius: 6.0,
                rgba: [0x22, 0x33, 0x44, 0xFF],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetRectRounded");

    bridge
        .handle_guest_message(
            GuestMessage::WindowClose { window: 1 },
            &mem,
            Some(&mut out),
            now,
        )
        .expect("WindowClose parent mid-frame");

    assert_eq!(bridge.popup_count(), 0);
    assert_eq!(bridge.fresco_window_id(1), None);
    assert_eq!(bridge.fresco_window_id(100), None);

    // Bridge must be uncorked and healthy for subsequent synchronous RPCs & windows.
    bridge
        .handle_guest_message(
            GuestMessage::FontOpen(FontOpen {
                req_id: 1,
                name: "system-sans".into(),
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("FontOpen after mid-frame WindowClose");

    drop(bridge);
    let _ = server_thread.join();
    let ops = drain_recorded(&rx);

    let pos_begin = ops
        .iter()
        .position(|m| m.op == control::OP_SCENE_FRAME_BEGIN)
        .expect("OP_SCENE_FRAME_BEGIN");
    let pos_end = ops
        .iter()
        .position(|m| m.op == control::OP_SCENE_FRAME_END)
        .expect("OP_SCENE_FRAME_END");
    let pos_destroy_popup = ops
        .iter()
        .position(|m| {
            m.op == control::OP_WINDOW_DESTROY
                && decode::<WindowDestroyPayload>(&m.payload)
                    .map(|p| p.window_id == fpopup)
                    .unwrap_or(false)
        })
        .expect("OP_WINDOW_DESTROY(popup)");
    let pos_destroy_parent = ops
        .iter()
        .position(|m| {
            m.op == control::OP_WINDOW_DESTROY
                && decode::<WindowDestroyPayload>(&m.payload)
                    .map(|p| p.window_id == fparent)
                    .unwrap_or(false)
        })
        .expect("OP_WINDOW_DESTROY(parent)");

    assert!(
        pos_begin < pos_end,
        "OP_SCENE_FRAME_BEGIN ({pos_begin}) must precede OP_SCENE_FRAME_END ({pos_end})"
    );
    assert!(
        pos_end < pos_destroy_popup,
        "OP_SCENE_FRAME_END ({pos_end}) must precede OP_WINDOW_DESTROY(popup) ({pos_destroy_popup})"
    );
    assert!(
        pos_destroy_popup < pos_destroy_parent,
        "OP_WINDOW_DESTROY(popup) ({pos_destroy_popup}) must precede OP_WINDOW_DESTROY(parent) ({pos_destroy_parent})"
    );
    assert_eq!(
        ops[pos_end].flags, fparent as u16,
        "OP_SCENE_FRAME_END must target parent fresco window"
    );
}

#[test]
fn nested_begin_mid_frame_aborts_uncorks_and_allows_recovery() {
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let mem = SliceGuestMemory::default();
    let now = Instant::now();
    let mut out = Vec::new();

    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin v1");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetRectRounded {
                node_id: 1,
                z: 0,
                x: 4.0,
                y: 4.0,
                w: 80.0,
                h: 30.0,
                radius: 4.0,
                rgba: [0x11, 0x22, 0x33, 0xFF],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetRectRounded");

    // Hostile nested Begin while frame v1 is active and corked.
    let err = bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 2, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect_err("nested BEGIN must fail closed");
    assert!(matches!(err, BridgeError::Invalid(_)));

    // Fire-and-forget title update must flush immediately (proving stream is uncorked).
    bridge
        .set_window_title(1, "recovered-after-nested-begin")
        .expect("set_window_title");

    let mut seen_before_recovery = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        while let Ok(item) = rx.try_recv() {
            seen_before_recovery.push(item);
        }
        if seen_before_recovery
            .iter()
            .any(|m| m.op == control::OP_WINDOW_SET_TITLE)
        {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        seen_before_recovery
            .iter()
            .any(|m| m.op == control::OP_SCENE_FRAME_END),
        "nested BEGIN must emit OP_SCENE_FRAME_END to uncork"
    );
    assert!(
        seen_before_recovery
            .iter()
            .any(|m| m.op == control::OP_WINDOW_SET_TITLE),
        "fire-and-forget op after nested BEGIN must arrive immediately (uncorked)"
    );

    // Synchronous RPC must succeed without deadlock.
    bridge
        .handle_guest_message(
            GuestMessage::FontOpen(FontOpen {
                req_id: 9,
                name: "system-sans".into(),
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("FontOpen after nested BEGIN");

    // Subsequent normal Begin..End frame must succeed cleanly.
    out.clear();
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 3, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin v3 after recovery");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetRectRounded {
                node_id: 2,
                z: 0,
                x: 8.0,
                y: 8.0,
                w: 90.0,
                h: 32.0,
                radius: 6.0,
                rgba: [0x55, 0x66, 0x77, 0xFF],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetRectRounded v3");
    bridge
        .handle_guest_message(GuestMessage::End { version: 3 }, &mem, Some(&mut out), now)
        .expect("End v3");

    let host_msgs = read_all_host_messages(&out);
    assert!(matches!(
        host_msgs.as_slice(),
        [HostMessage::Ack(Ack::Holds {
            window: 1,
            epoch: 1,
            version: 3
        })]
    ));

    drop(bridge);
    let _ = server_thread.join();
    let mut all_ops = seen_before_recovery;
    all_ops.extend(drain_recorded(&rx));

    let begins = all_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_FRAME_BEGIN)
        .count();
    let ends = all_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_FRAME_END)
        .count();
    let presents = all_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT)
        .count();
    assert_eq!(begins, 2);
    assert_eq!(ends, 2);
    assert_eq!(presents, 1);
}

#[test]
fn tiled_texture_xf_exact_band_boundary_f32_rounding_and_straddle_reject() {
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let now = Instant::now();
    let mut out = Vec::new();

    // 2048 x 2107 RGBA8 = 17,260,544 bytes (> MAX_BAND_BYTES 16,773,120).
    // Band 0: y = 0..2047 (height 2047). Band 1: y = 2047..2107 (height 60).
    let width = 2048u32;
    let height = 2107u32;
    let tiled_mem = SliceGuestMemory {
        bytes: vec![0x5Au8; (width as usize) * (height as usize) * 4],
    };

    // Confirm the exact f32 1-ULP rounding edge case that triggered false rejection:
    let exact_band1_v0 = 2047.0_f32 / 2107.0_f32;
    assert!(
        exact_band1_v0 * (height as f32) < 2047.0_f32,
        "precondition: f32 multiply rounds 1 ULP below 2047.0"
    );

    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, FEATURE_SCENE_V2)),
            &tiled_mem,
            Some(&mut out),
            now,
        )
        .expect("Begin tiled 2048x2107");
    bridge
        .handle_guest_message(
            GuestMessage::ShmSurface(peregrinus_wire::ShmSurfaceDesc {
                slot_id: 5,
                width,
                height,
                stride: width * 4,
                format: PixelFormat::Rgba8,
                dmg_x: 0,
                dmg_y: 0,
                dmg_w: width,
                dmg_h: height,
                segments: vec![peregrinus_wire::GuestSgSeg {
                    gpa: 0,
                    len: width * height * 4,
                }],
            }),
            &tiled_mem,
            Some(&mut out),
            now,
        )
        .expect("ShmSurface 2048x2107");

    // Exact pixel-aligned band-1 boundary UV must succeed and remap v0 -> 0.0.
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetTextureXf {
                node_id: 10,
                slot_id: 5,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                w: 2048.0,
                h: 60.0,
                uv_rect: [0.0, exact_band1_v0, 1.0, 1.0],
                opacity: 1.0,
                clip: None,
            }),
            &tiled_mem,
            Some(&mut out),
            now,
        )
        .expect("exact band-1 boundary UV must succeed");

    // Exact pixel-aligned band-0 boundary UV must also succeed.
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetTextureXf {
                node_id: 11,
                slot_id: 5,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                w: 2048.0,
                h: 2047.0,
                uv_rect: [0.0, 0.0, 1.0, exact_band1_v0],
                opacity: 1.0,
                clip: None,
            }),
            &tiled_mem,
            Some(&mut out),
            now,
        )
        .expect("exact band-0 boundary UV must succeed");

    bridge
        .handle_guest_message(
            GuestMessage::End { version: 1 },
            &tiled_mem,
            Some(&mut out),
            now,
        )
        .expect("End tiled boundary frame");

    // Genuine 0.05-px band straddle (2046.95..2107.0) must STILL fail closed!
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 2, FEATURE_SCENE_V2)),
            &tiled_mem,
            Some(&mut out),
            now,
        )
        .expect("Begin straddle check");
    let straddle_v0 = (2046.95_f64 / 2107.0_f64) as f32;
    let err = bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetTextureXf {
                node_id: 12,
                slot_id: 5,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                w: 2048.0,
                h: 61.0,
                uv_rect: [0.0, straddle_v0, 1.0, 1.0],
                opacity: 1.0,
                clip: None,
            }),
            &tiled_mem,
            Some(&mut out),
            now,
        )
        .expect_err("0.05-px band straddle must fail closed");
    assert!(matches!(err, BridgeError::Invalid(_)));

    drop(bridge);
    let _ = server_thread.join();
    let ops = drain_recorded(&rx);

    let tex_xfs: Vec<TextureXfParams> = ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .map(|m| decode::<SceneNodeSetPayload>(&m.payload).expect("SceneNodeSetPayload"))
        .filter(|ns| ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE_XF)
        .map(|ns| decode(&ns.params).expect("TextureXfParams"))
        .collect();
    assert_eq!(tex_xfs.len(), 2);
    assert_ne!(
        tex_xfs[0].slot_id, tex_xfs[1].slot_id,
        "band 1 and band 0 boundary slices must resolve to distinct Fresco band slots"
    );
    assert_eq!(
        tex_xfs[0].uv_rect[1], 0.0,
        "band-1 boundary UV v0 must remap cleanly to 0.0"
    );
    assert_eq!(tex_xfs[0].uv_rect[3], 1.0);
    assert_eq!(tex_xfs[1].uv_rect[1], 0.0);
    assert!(approx_eq(tex_xfs[1].uv_rect[3], 1.0, 1e-4));
}

#[test]
fn mid_frame_rejected_rpc_does_not_split_active_frame() {
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let mem = SliceGuestMemory::default();
    let now = Instant::now();
    let mut out = Vec::new();

    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetRectRounded {
                node_id: 1,
                z: 0,
                x: 0.0,
                y: 0.0,
                w: 50.0,
                h: 24.0,
                radius: 4.0,
                rgba: [0x10, 0x20, 0x30, 0xFF],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetRectRounded 1");

    // Rejected mid-frame TextMeasure(unowned font_id=777) must not uncork or send OP_TEXT_MEASURE.
    let tm_err = bridge
        .handle_guest_message(
            GuestMessage::TextMeasure(TextMeasure {
                req_id: 1,
                font_id: 777,
                size_px: 14.0,
                weight: 400,
                text: "hello".into(),
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect_err("unowned TextMeasure must fail closed");
    assert!(matches!(tm_err, BridgeError::Invalid(_)));

    // Rejected mid-frame PopupOpen(unknown parent) & PopupPlace(unknown popup) must not split frame.
    let po_err = bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 200,
                parent_window: 999,
                anchor: [0.0, 0.0, 10.0, 10.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 80,
                height: 40,
                grab: false,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect_err("PopupOpen unknown parent must fail closed");
    assert!(matches!(po_err, BridgeError::Invalid(_)));

    let pp_err = bridge
        .handle_guest_message(
            GuestMessage::PopupPlace(PopupPlace {
                popup_id: 888,
                anchor: [0.0, 0.0, 10.0, 10.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 80,
                height: 40,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect_err("PopupPlace unknown popup must fail closed");
    assert!(matches!(pp_err, BridgeError::Invalid(_)));

    // Give mock frescod a moment; frame must remain corked with zero OP_SCENE_FRAME_END.
    thread::sleep(Duration::from_millis(50));
    let mid_ops = drain_recorded(&rx);
    assert!(
        !mid_ops
            .iter()
            .any(|m| m.op == control::OP_SCENE_FRAME_END
                || m.op == control::OP_TEXT_MEASURE
                || m.op == control::OP_POPUP_CREATE
                || m.op == control::OP_POPUP_PLACE),
        "rejected mid-frame RPCs must not emit OP_SCENE_FRAME_END or unauthorized RPC ops"
    );

    // Continue and finish the unbroken frame cleanly.
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetRectRounded {
                node_id: 2,
                z: 1,
                x: 60.0,
                y: 0.0,
                w: 50.0,
                h: 24.0,
                radius: 4.0,
                rgba: [0x40, 0x50, 0x60, 0xFF],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetRectRounded 2");
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .expect("End unbroken frame");

    let host_msgs = read_all_host_messages(&out);
    assert!(matches!(
        host_msgs.as_slice(),
        [HostMessage::Ack(Ack::Holds {
            window: 1,
            epoch: 1,
            version: 1
        })]
    ));

    drop(bridge);
    let _ = server_thread.join();
    let mut all_ops = mid_ops;
    all_ops.extend(drain_recorded(&rx));

    let begins = all_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_FRAME_BEGIN)
        .count();
    let ends = all_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_FRAME_END)
        .count();
    let measures = all_ops
        .iter()
        .filter(|m| m.op == control::OP_TEXT_MEASURE)
        .count();
    assert_eq!(begins, 1, "frame must remain a single unbroken bracket");
    assert_eq!(ends, 1, "frame must remain a single unbroken bracket");
    assert_eq!(measures, 0, "unowned TextMeasure must not emit OP_TEXT_MEASURE");
}

// ---------------------------------------------------------------------------
// 12. M1 Iteration 3 Regression Tests (NodeSetSurface v1/v2 Damage Tracking)
// ---------------------------------------------------------------------------

fn wait_for_frame_ops(rx: &mpsc::Receiver<RecordedWire>) -> Vec<RecordedWire> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut collected = Vec::new();
    let mut saw_present = false;
    while Instant::now() < deadline && !saw_present {
        for item in drain_recorded(rx) {
            if item.op == control::OP_WINDOW_PRESENT
                || item.op == control::OP_WINDOW_PRESENT_DAMAGE
            {
                saw_present = true;
            }
            collected.push(item);
        }
        if !saw_present {
            thread::sleep(Duration::from_millis(5));
        }
    }
    assert!(saw_present, "expected present op from mock frescod");
    collected
}

#[test]
fn legacy_v1_node_set_surface_preserves_damage_and_reposition_emits_full_present() {
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let mem = SliceGuestMemory::default();
    let now = Instant::now();
    let mut out = Vec::new();

    // Frame 1 (legacy FEN1 v1, features = 0):
    // Begin -> Blob + SlotSetBlob(32x32) + redundant NodeSetSurface(0, 0, 32, 32) -> End.
    // Must emit OP_WINDOW_PRESENT_DAMAGE(0, 0, 32, 32), NOT full OP_WINDOW_PRESENT.
    let full_rgba = vec![0x33u8; 32 * 32 * 4];
    let full_sha: [u8; 32] = Sha256::digest(&full_rgba).into();
    bridge
        .handle_guest_message(GuestMessage::Blob(full_rgba), &mem, Some(&mut out), now)
        .expect("Blob");
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, 0)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin v1 frame 1");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotSetBlob {
                slot_id: 1,
                width: 32,
                height: 32,
                format: PixelFormat::Rgba8,
                sha256: full_sha,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotSetBlob");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetSurface {
                node_id: 1,
                z: 0,
                x: 0,
                y: 0,
                width: 32,
                height: 32,
                slot_id: 1,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("redundant NodeSetSurface frame 1");
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .expect("End v1 frame 1");

    let f1_ops = wait_for_frame_ops(&rx);
    let f1_full = f1_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT)
        .count();
    let f1_dmg: Vec<WindowPresentDamagePayload> = f1_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE)
        .map(|m| decode(&m.payload).expect("WindowPresentDamagePayload"))
        .collect();
    let f1_textures = f1_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .map(|m| decode::<SceneNodeSetPayload>(&m.payload).expect("SceneNodeSetPayload"))
        .filter(|ns| ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE)
        .count();
    assert_eq!(f1_full, 0, "v1 frame 1 must not emit full OP_WINDOW_PRESENT");
    assert_eq!(f1_dmg.len(), 1, "v1 frame 1 must emit OP_WINDOW_PRESENT_DAMAGE");
    assert_eq!((f1_dmg[0].damage.x, f1_dmg[0].damage.y, f1_dmg[0].damage.w, f1_dmg[0].damage.h), (0, 0, 32, 32));
    assert_eq!(f1_textures, 1, "redundant v1 NodeSetSurface must not re-emit texture node");

    // Frame 2 (legacy FEN1 v1, features = 0):
    // SlotUpdateRegion(8x8) + redundant NodeSetSurface(0, 0, 32, 32) -> OP_WINDOW_PRESENT_DAMAGE(8x8).
    let patch_rgba = vec![0x77u8; 8 * 8 * 4];
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 2, 0)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin v1 frame 2");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotUpdateRegion {
                slot_id: 1,
                x: 4,
                y: 6,
                width: 8,
                height: 8,
                format: PixelFormat::Rgba8,
                pixels: patch_rgba.clone(),
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotUpdateRegion frame 2");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetSurface {
                node_id: 1,
                z: 0,
                x: 0,
                y: 0,
                width: 32,
                height: 32,
                slot_id: 1,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("redundant NodeSetSurface frame 2");
    bridge
        .handle_guest_message(GuestMessage::End { version: 2 }, &mem, Some(&mut out), now)
        .expect("End v1 frame 2");

    let f2_ops = wait_for_frame_ops(&rx);
    let f2_full = f2_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT)
        .count();
    let f2_dmg: Vec<WindowPresentDamagePayload> = f2_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE)
        .map(|m| decode(&m.payload).expect("WindowPresentDamagePayload"))
        .collect();
    let f2_region = f2_ops
        .iter()
        .filter(|m| m.op == control::OP_SLOT_UPDATE_REGION)
        .count();
    let f2_textures = f2_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .map(|m| decode::<SceneNodeSetPayload>(&m.payload).expect("SceneNodeSetPayload"))
        .filter(|ns| ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE)
        .count();
    assert_eq!(f2_region, 1);
    assert_eq!(f2_textures, 0);
    assert_eq!(f2_full, 0, "v1 damage frame 2 must not emit full OP_WINDOW_PRESENT");
    assert_eq!(f2_dmg.len(), 1, "v1 damage frame 2 must emit OP_WINDOW_PRESENT_DAMAGE");
    assert_eq!((f2_dmg[0].damage.x, f2_dmg[0].damage.y, f2_dmg[0].damage.w, f2_dmg[0].damage.h), (4, 6, 8, 8));

    // Frame 3 (legacy FEN1 v1, features = 0):
    // Reposition via NodeSetSurface(10, 20, 32, 32) MUST emit updated TextureParams and full OP_WINDOW_PRESENT.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 3, 0)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin v1 frame 3");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotUpdateRegion {
                slot_id: 1,
                x: 0,
                y: 0,
                width: 8,
                height: 8,
                format: PixelFormat::Rgba8,
                pixels: patch_rgba.clone(),
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotUpdateRegion frame 3");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetSurface {
                node_id: 1,
                z: 0,
                x: 10,
                y: 20,
                width: 32,
                height: 32,
                slot_id: 1,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("reposition NodeSetSurface frame 3");
    bridge
        .handle_guest_message(GuestMessage::End { version: 3 }, &mem, Some(&mut out), now)
        .expect("End v1 frame 3");

    let f3_ops = wait_for_frame_ops(&rx);
    let f3_full = f3_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT)
        .count();
    let f3_dmg = f3_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE)
        .count();
    let f3_textures: Vec<TextureParams> = f3_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .map(|m| decode::<SceneNodeSetPayload>(&m.payload).expect("SceneNodeSetPayload"))
        .filter(|ns| ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE)
        .map(|ns| decode::<TextureParams>(&ns.params).expect("TextureParams"))
        .collect();
    assert_eq!(f3_dmg, 0, "v1 reposition must not emit scissored OP_WINDOW_PRESENT_DAMAGE");
    assert_eq!(f3_full, 1, "v1 reposition must emit full OP_WINDOW_PRESENT");
    assert_eq!(f3_textures.len(), 1);
    assert_eq!(
        (f3_textures[0].x, f3_textures[0].y, f3_textures[0].w, f3_textures[0].h),
        (10.0, 20.0, 32.0, 32.0)
    );

    // Frame 4 (legacy FEN1 v1, features = 0):
    // Subsequent SlotUpdateRegion while installed_rect is (10, 20, 32, 32) != (0, 0, 32, 32)
    // must NOT reuse slot-space damage present; it rebinds at (0, 0, 32, 32) with full present.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 4, 0)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin v1 frame 4");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotUpdateRegion {
                slot_id: 1,
                x: 0,
                y: 0,
                width: 8,
                height: 8,
                format: PixelFormat::Rgba8,
                pixels: patch_rgba,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotUpdateRegion frame 4");
    bridge
        .handle_guest_message(GuestMessage::End { version: 4 }, &mem, Some(&mut out), now)
        .expect("End v1 frame 4");

    let f4_ops = wait_for_frame_ops(&rx);
    let f4_full = f4_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT)
        .count();
    let f4_dmg = f4_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE)
        .count();
    let f4_region = f4_ops
        .iter()
        .filter(|m| m.op == control::OP_SLOT_UPDATE_REGION)
        .count();
    assert_eq!(
        f4_region, 0,
        "can_damage_update must refuse shortcut when installed_rect != (0, 0, w, h)"
    );
    assert_eq!(f4_dmg, 0, "moving node back to (0, 0) must not emit scissored damage present");
    assert_eq!(f4_full, 1, "moving node back to (0, 0) must emit full OP_WINDOW_PRESENT");

    drop(bridge);
    let _ = server_thread.join();
}

#[test]
fn multiband_and_shm_node_set_surface_reposition_and_v1_damage_regression() {
    // Part A: Multi-band surface (2048 x 2107 -> band 0 y=0 h=2047, band 1 y=2047 h=60).
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let now = Instant::now();
    let mut out = Vec::new();
    let width = 2048u32;
    let height = 2107u32;
    let tiled_mem = SliceGuestMemory {
        bytes: vec![0x22u8; (width as usize) * (height as usize) * 4],
    };

    // Frame 1 (v1, features = 0): multi-band ShmSurface + redundant NodeSetSurface(0, 0, w, h)
    // must preserve OP_WINDOW_PRESENT_DAMAGE without re-emitting band texture nodes.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, 0)),
            &tiled_mem,
            Some(&mut out),
            now,
        )
        .expect("Begin multiband frame 1");
    bridge
        .handle_guest_message(
            GuestMessage::ShmSurface(peregrinus_wire::ShmSurfaceDesc {
                slot_id: 2,
                width,
                height,
                stride: width * 4,
                format: PixelFormat::Rgba8,
                dmg_x: 0,
                dmg_y: 0,
                dmg_w: width,
                dmg_h: height,
                segments: vec![peregrinus_wire::GuestSgSeg {
                    gpa: 0,
                    len: width * height * 4,
                }],
            }),
            &tiled_mem,
            Some(&mut out),
            now,
        )
        .expect("ShmSurface multiband");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetSurface {
                node_id: 2,
                z: 0,
                x: 0,
                y: 0,
                width,
                height,
                slot_id: 2,
            }),
            &tiled_mem,
            Some(&mut out),
            now,
        )
        .expect("redundant multiband NodeSetSurface");
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &tiled_mem, Some(&mut out), now)
        .expect("End multiband frame 1");

    let f1_ops = wait_for_frame_ops(&rx);
    let f1_textures = f1_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .map(|m| decode::<SceneNodeSetPayload>(&m.payload).expect("SceneNodeSetPayload"))
        .filter(|ns| ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE)
        .count();
    assert_eq!(f1_textures, 2, "only the 2 initial band texture nodes should be emitted");
    assert_eq!(
        f1_ops.iter().filter(|m| m.op == control::OP_WINDOW_PRESENT).count(),
        0
    );
    assert_eq!(
        f1_ops
            .iter()
            .filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE)
            .count(),
        1
    );

    // Frame 2 (v1, features = 0): reposition multi-band surface to (12, 34) MUST update both bands
    // and emit full OP_WINDOW_PRESENT.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 2, 0)),
            &tiled_mem,
            Some(&mut out),
            now,
        )
        .expect("Begin multiband frame 2");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetSurface {
                node_id: 2,
                z: 0,
                x: 12,
                y: 34,
                width,
                height,
                slot_id: 2,
            }),
            &tiled_mem,
            Some(&mut out),
            now,
        )
        .expect("reposition multiband NodeSetSurface");
    bridge
        .handle_guest_message(GuestMessage::End { version: 2 }, &tiled_mem, Some(&mut out), now)
        .expect("End multiband frame 2");

    let f2_ops = wait_for_frame_ops(&rx);
    let f2_textures: Vec<TextureParams> = f2_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .map(|m| decode::<SceneNodeSetPayload>(&m.payload).expect("SceneNodeSetPayload"))
        .filter(|ns| ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE)
        .map(|ns| decode::<TextureParams>(&ns.params).expect("TextureParams"))
        .collect();
    assert_eq!(f2_textures.len(), 2, "reposition must update both bands");
    assert_eq!(
        (f2_textures[0].x, f2_textures[0].y, f2_textures[0].w, f2_textures[0].h),
        (12.0, 34.0, 2048.0, 2047.0)
    );
    assert_eq!(
        (f2_textures[1].x, f2_textures[1].y, f2_textures[1].w, f2_textures[1].h),
        (12.0, 34.0 + 2047.0, 2048.0, 60.0)
    );
    assert_eq!(
        f2_ops
            .iter()
            .filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE)
            .count(),
        0,
        "multiband reposition must not emit OP_WINDOW_PRESENT_DAMAGE"
    );
    assert_eq!(
        f2_ops.iter().filter(|m| m.op == control::OP_WINDOW_PRESENT).count(),
        1,
        "multiband reposition must emit full OP_WINDOW_PRESENT"
    );

    // Frame 3: hostile y = i32::MAX overflow on multi-band y + band.y must fail closed.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 3, 0)),
            &tiled_mem,
            Some(&mut out),
            now,
        )
        .expect("Begin multiband overflow frame");
    let ov_err = bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetSurface {
                node_id: 2,
                z: 0,
                x: 0,
                y: i32::MAX,
                width,
                height,
                slot_id: 2,
            }),
            &tiled_mem,
            Some(&mut out),
            now,
        )
        .expect_err("y = i32::MAX + band.y must fail closed with Overflow");
    assert!(matches!(ov_err, BridgeError::Overflow(_)));

    drop(bridge);
    let _ = server_thread.join();

    // Part B: SHM slot ring (`use_shm_slots = true`) redundant v1 NodeSetSurface preserves damage,
    // while SHM NodeSetSurface reposition emits full OP_WINDOW_PRESENT.
    let (mut shm_bridge, shm_rx, _shm_ev_tx, shm_server) =
        new_test_bridge(MockFrescodConfig::default());
    shm_bridge.set_shm_slots(true, 2);
    let mem = SliceGuestMemory::default();
    let shm_rgba = vec![0x55u8; 16 * 16 * 4];
    let shm_sha: [u8; 32] = Sha256::digest(&shm_rgba).into();
    shm_bridge
        .handle_guest_message(GuestMessage::Blob(shm_rgba), &mem, Some(&mut out), now)
        .expect("SHM Blob");
    shm_bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, 0)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin SHM frame 1");
    shm_bridge
        .handle_guest_message(
            make_op(SceneOp::SlotSetBlob {
                slot_id: 3,
                width: 16,
                height: 16,
                format: PixelFormat::Rgba8,
                sha256: shm_sha,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SHM SlotSetBlob");
    shm_bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetSurface {
                node_id: 3,
                z: 0,
                x: 0,
                y: 0,
                width: 16,
                height: 16,
                slot_id: 3,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SHM redundant NodeSetSurface");
    shm_bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .expect("End SHM frame 1");

    let s1_ops = wait_for_frame_ops(&shm_rx);
    assert_eq!(
        s1_ops.iter().filter(|m| m.op == control::OP_WINDOW_PRESENT).count(),
        0,
        "SHM v1 redundant NodeSetSurface must preserve damage present"
    );
    assert_eq!(
        s1_ops
            .iter()
            .filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE)
            .count(),
        1
    );

    shm_bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 2, 0)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin SHM frame 2");
    shm_bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetSurface {
                node_id: 3,
                z: 0,
                x: 8,
                y: 12,
                width: 16,
                height: 16,
                slot_id: 3,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SHM reposition NodeSetSurface");
    shm_bridge
        .handle_guest_message(GuestMessage::End { version: 2 }, &mem, Some(&mut out), now)
        .expect("End SHM frame 2");

    let s2_ops = wait_for_frame_ops(&shm_rx);
    let s2_textures: Vec<TextureParams> = s2_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .map(|m| decode::<SceneNodeSetPayload>(&m.payload).expect("SceneNodeSetPayload"))
        .filter(|ns| ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE)
        .map(|ns| decode::<TextureParams>(&ns.params).expect("TextureParams"))
        .collect();
    assert_eq!(s2_textures.len(), 1);
    assert_eq!(
        (s2_textures[0].x, s2_textures[0].y, s2_textures[0].w, s2_textures[0].h),
        (8.0, 12.0, 16.0, 16.0)
    );
    assert_eq!(
        s2_ops
            .iter()
            .filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE)
            .count(),
        0
    );
    assert_eq!(
        s2_ops.iter().filter(|m| m.op == control::OP_WINDOW_PRESENT).count(),
        1
    );

    drop(shm_bridge);
    let _ = shm_server.join();
}

// ---------------------------------------------------------------------------
// 13. M1 Iteration 4 Regression Tests (None->Some Damage & SlotClear Bracketing)
// ---------------------------------------------------------------------------

#[test]
fn v2_to_v1_subrect_slot_update_region_emits_full_present() {
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let mem = SliceGuestMemory::default();
    let now = Instant::now();
    let mut out = Vec::new();

    // Frame 1 (v2): SlotSetBlob(32x32) -> installed_rect == None (no auto texture node).
    let full_rgba = vec![0x33u8; 32 * 32 * 4];
    let full_sha: [u8; 32] = Sha256::digest(&full_rgba).into();
    bridge
        .handle_guest_message(GuestMessage::Blob(full_rgba), &mem, Some(&mut out), now)
        .expect("Blob");
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin v2 frame 1");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotSetBlob {
                slot_id: 1,
                width: 32,
                height: 32,
                format: PixelFormat::Rgba8,
                sha256: full_sha,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotSetBlob v2");
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .expect("End v2 frame 1");
    let f1_ops = wait_for_frame_ops(&rx);
    let f1_textures = f1_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .map(|m| decode::<SceneNodeSetPayload>(&m.payload).expect("SceneNodeSetPayload"))
        .filter(|ns| ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE)
        .count();
    assert_eq!(f1_textures, 0, "v2 frame 1 must not auto-install texture node");

    // Frame 2 (v1, features = 0): existing slot transitions None -> Some via sub-rect
    // SlotUpdateRegion(4, 6, 8, 8) -> must emit full OP_WINDOW_PRESENT (not scissored!).
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 2, 0)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin v1 frame 2");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotUpdateRegion {
                slot_id: 1,
                x: 4,
                y: 6,
                width: 8,
                height: 8,
                format: PixelFormat::Rgba8,
                pixels: vec![0x99u8; 8 * 8 * 4],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotUpdateRegion v1");
    bridge
        .handle_guest_message(GuestMessage::End { version: 2 }, &mem, Some(&mut out), now)
        .expect("End v1 frame 2");

    let f2_ops = wait_for_frame_ops(&rx);
    let f2_textures: Vec<TextureParams> = f2_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .map(|m| decode::<SceneNodeSetPayload>(&m.payload).expect("SceneNodeSetPayload"))
        .filter(|ns| ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE)
        .map(|ns| decode::<TextureParams>(&ns.params).expect("TextureParams"))
        .collect();
    let f2_full = f2_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT)
        .count();
    let f2_dmg = f2_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE)
        .count();
    assert_eq!(f2_textures.len(), 1);
    assert_eq!(
        (f2_textures[0].x, f2_textures[0].y, f2_textures[0].w, f2_textures[0].h),
        (0.0, 0.0, 32.0, 32.0)
    );
    assert_eq!(f2_full, 1, "v2 -> v1 None -> Some must emit full OP_WINDOW_PRESENT");
    assert_eq!(f2_dmg, 0, "v2 -> v1 None -> Some must not emit scissored damage present");

    drop(bridge);
    let _ = server_thread.join();
}

#[test]
fn v2_to_v1_subrect_shm_surface_emits_full_present() {
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    bridge.set_shm_slots(true, 2);
    let now = Instant::now();
    let mut out = Vec::new();
    let mem = SliceGuestMemory {
        bytes: vec![0x44u8; 16 * 16 * 4],
    };

    // Frame 1 (v2, SHM): ShmSurface(16x16) -> no auto texture node installed.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin v2 SHM frame 1");
    bridge
        .handle_guest_message(
            GuestMessage::ShmSurface(peregrinus_wire::ShmSurfaceDesc {
                slot_id: 1,
                width: 16,
                height: 16,
                stride: 16 * 4,
                format: PixelFormat::Rgba8,
                dmg_x: 0,
                dmg_y: 0,
                dmg_w: 16,
                dmg_h: 16,
                segments: vec![peregrinus_wire::GuestSgSeg {
                    gpa: 0,
                    len: 16 * 16 * 4,
                }],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("ShmSurface v2");
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .expect("End v2 SHM frame 1");
    let f1_ops = wait_for_frame_ops(&rx);
    let f1_textures = f1_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .map(|m| decode::<SceneNodeSetPayload>(&m.payload).expect("SceneNodeSetPayload"))
        .filter(|ns| ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE)
        .count();
    assert_eq!(f1_textures, 0);

    // Frame 2 (v1, SHM): existing slot transitions None -> Some via sub-rect ShmSurface(2,2,4,4)
    // -> must emit full OP_WINDOW_PRESENT (full == 1, dmg == 0).
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 2, 0)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin v1 SHM frame 2");
    bridge
        .handle_guest_message(
            GuestMessage::ShmSurface(peregrinus_wire::ShmSurfaceDesc {
                slot_id: 1,
                width: 16,
                height: 16,
                stride: 16 * 4,
                format: PixelFormat::Rgba8,
                dmg_x: 2,
                dmg_y: 2,
                dmg_w: 4,
                dmg_h: 4,
                segments: vec![peregrinus_wire::GuestSgSeg {
                    gpa: 0,
                    len: 16 * 16 * 4,
                }],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("ShmSurface v1");
    bridge
        .handle_guest_message(GuestMessage::End { version: 2 }, &mem, Some(&mut out), now)
        .expect("End v1 SHM frame 2");

    let f2_ops = wait_for_frame_ops(&rx);
    let f2_textures: Vec<TextureParams> = f2_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .map(|m| decode::<SceneNodeSetPayload>(&m.payload).expect("SceneNodeSetPayload"))
        .filter(|ns| ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE)
        .map(|ns| decode::<TextureParams>(&ns.params).expect("TextureParams"))
        .collect();
    let f2_full = f2_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT)
        .count();
    let f2_dmg = f2_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE)
        .count();
    assert_eq!(f2_textures.len(), 1);
    assert_eq!(
        (f2_textures[0].x, f2_textures[0].y, f2_textures[0].w, f2_textures[0].h),
        (0.0, 0.0, 16.0, 16.0)
    );
    assert_eq!(f2_full, 1, "SHM v2 -> v1 None -> Some must emit full OP_WINDOW_PRESENT");
    assert_eq!(f2_dmg, 0, "SHM v2 -> v1 None -> Some must not emit OP_WINDOW_PRESENT_DAMAGE");

    drop(bridge);
    let _ = server_thread.join();
}

#[test]
fn initial_brand_new_shm_surface_subrect_damage_forces_full_surface_damage_and_unions() {
    let now = Instant::now();
    let mut out = Vec::new();
    let mem = SliceGuestMemory {
        bytes: vec![0x66u8; 32 * 32 * 4],
    };

    // Part A: Non-SHM fallback (tiled path), brand-new Frame 1 ShmSurface(32x32, dmg=(4,6,8,8))
    // must emit OP_WINDOW_PRESENT_DAMAGE(0, 0, 32, 32), NOT (4, 6, 8, 8).
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, 0)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 1");
    bridge
        .handle_guest_message(
            GuestMessage::ShmSurface(peregrinus_wire::ShmSurfaceDesc {
                slot_id: 1,
                width: 32,
                height: 32,
                stride: 32 * 4,
                format: PixelFormat::Rgba8,
                dmg_x: 4,
                dmg_y: 6,
                dmg_w: 8,
                dmg_h: 8,
                segments: vec![peregrinus_wire::GuestSgSeg {
                    gpa: 0,
                    len: 32 * 32 * 4,
                }],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("ShmSurface frame 1");
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .expect("End frame 1");

    let f1_ops = wait_for_frame_ops(&rx);
    let f1_full = f1_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT)
        .count();
    let f1_dmg: Vec<WindowPresentDamagePayload> = f1_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE)
        .map(|m| decode(&m.payload).expect("WindowPresentDamagePayload"))
        .collect();
    assert_eq!(f1_full, 0);
    assert_eq!(f1_dmg.len(), 1);
    assert_eq!(
        (f1_dmg[0].damage.x, f1_dmg[0].damage.y, f1_dmg[0].damage.w, f1_dmg[0].damage.h),
        (0, 0, 32, 32),
        "brand-new non-SHM ShmSurface must force full (0,0,32,32) damage"
    );

    // Multi-upload Frame 2: brand-new slot 2 (32x32) followed by sub-rect SlotUpdateRegion(4,6,8,8)
    // on slot 1 must NOT shrink pending_damage from (0,0,32,32) down to (4,6,8,8).
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 2, 0)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 2");
    bridge
        .handle_guest_message(
            GuestMessage::ShmSurface(peregrinus_wire::ShmSurfaceDesc {
                slot_id: 2,
                width: 32,
                height: 32,
                stride: 32 * 4,
                format: PixelFormat::Rgba8,
                dmg_x: 4,
                dmg_y: 6,
                dmg_w: 8,
                dmg_h: 8,
                segments: vec![peregrinus_wire::GuestSgSeg {
                    gpa: 0,
                    len: 32 * 32 * 4,
                }],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("brand-new slot 2");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotUpdateRegion {
                slot_id: 1,
                x: 4,
                y: 6,
                width: 8,
                height: 8,
                format: PixelFormat::Rgba8,
                pixels: vec![0x88u8; 8 * 8 * 4],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("sub-rect slot 1");
    bridge
        .handle_guest_message(GuestMessage::End { version: 2 }, &mem, Some(&mut out), now)
        .expect("End frame 2");

    let f2_ops = wait_for_frame_ops(&rx);
    let f2_dmg: Vec<WindowPresentDamagePayload> = f2_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE)
        .map(|m| decode(&m.payload).expect("WindowPresentDamagePayload"))
        .collect();
    assert_eq!(f2_dmg.len(), 1);
    assert_eq!(
        (f2_dmg[0].damage.x, f2_dmg[0].damage.y, f2_dmg[0].damage.w, f2_dmg[0].damage.h),
        (0, 0, 32, 32),
        "sub-rect update must not shrink an earlier full-surface damage in the same frame"
    );

    // Multi-upload Frame 3: two disjoint sub-rect SlotUpdateRegions union into their bounding rect.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 3, 0)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 3");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotUpdateRegion {
                slot_id: 1,
                x: 2,
                y: 4,
                width: 4,
                height: 4,
                format: PixelFormat::Rgba8,
                pixels: vec![0x11u8; 4 * 4 * 4],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("region A");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotUpdateRegion {
                slot_id: 1,
                x: 20,
                y: 16,
                width: 6,
                height: 8,
                format: PixelFormat::Rgba8,
                pixels: vec![0x22u8; 6 * 8 * 4],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("region B");
    bridge
        .handle_guest_message(GuestMessage::End { version: 3 }, &mem, Some(&mut out), now)
        .expect("End frame 3");

    let f3_ops = wait_for_frame_ops(&rx);
    let f3_dmg: Vec<WindowPresentDamagePayload> = f3_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE)
        .map(|m| decode(&m.payload).expect("WindowPresentDamagePayload"))
        .collect();
    assert_eq!(f3_dmg.len(), 1);
    assert_eq!(
        (f3_dmg[0].damage.x, f3_dmg[0].damage.y, f3_dmg[0].damage.w, f3_dmg[0].damage.h),
        (2, 4, 24, 20),
        "disjoint sub-rect updates in one frame must union their damage rects"
    );

    drop(bridge);
    let _ = server_thread.join();

    // Part B: SHM ring (`use_shm_slots = true`), brand-new Frame 1 ShmSurface(32x32, dmg=(4,6,8,8))
    // must emit OP_WINDOW_PRESENT_DAMAGE(0, 0, 32, 32), NOT (4, 6, 8, 8).
    let (mut shm_bridge, shm_rx, _shm_ev_tx, shm_server) =
        new_test_bridge(MockFrescodConfig::default());
    shm_bridge.set_shm_slots(true, 2);
    shm_bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, 0)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin SHM frame 1");
    shm_bridge
        .handle_guest_message(
            GuestMessage::ShmSurface(peregrinus_wire::ShmSurfaceDesc {
                slot_id: 1,
                width: 32,
                height: 32,
                stride: 32 * 4,
                format: PixelFormat::Rgba8,
                dmg_x: 4,
                dmg_y: 6,
                dmg_w: 8,
                dmg_h: 8,
                segments: vec![peregrinus_wire::GuestSgSeg {
                    gpa: 0,
                    len: 32 * 32 * 4,
                }],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("ShmSurface SHM frame 1");
    shm_bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .expect("End SHM frame 1");

    let s1_ops = wait_for_frame_ops(&shm_rx);
    let s1_full = s1_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT)
        .count();
    let s1_dmg: Vec<WindowPresentDamagePayload> = s1_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE)
        .map(|m| decode(&m.payload).expect("WindowPresentDamagePayload"))
        .collect();
    assert_eq!(s1_full, 0);
    assert_eq!(s1_dmg.len(), 1);
    assert_eq!(
        (s1_dmg[0].damage.x, s1_dmg[0].damage.y, s1_dmg[0].damage.w, s1_dmg[0].damage.h),
        (0, 0, 32, 32),
        "brand-new SHM ring ShmSurface must force full (0,0,32,32) damage"
    );

    drop(shm_bridge);
    let _ = shm_server.join();
}

#[test]
fn slot_clear_brackets_auto_node_clear_and_forces_full_present() {
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let mem = SliceGuestMemory::default();
    let now = Instant::now();
    let mut out = Vec::new();

    let rgba32 = vec![0x22u8; 32 * 32 * 4];
    let sha32: [u8; 32] = Sha256::digest(&rgba32).into();
    let rgba16 = vec![0x55u8; 16 * 16 * 4];
    let sha16: [u8; 32] = Sha256::digest(&rgba16).into();
    bridge
        .handle_guest_message(GuestMessage::Blob(rgba32), &mem, Some(&mut out), now)
        .expect("Blob 32");
    bridge
        .handle_guest_message(GuestMessage::Blob(rgba16), &mem, Some(&mut out), now)
        .expect("Blob 16");

    // Frame 1 (v1): install slot 1 (32x32 at (0,0)) and slot 2 (16x16 placed at (50,50)).
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, 0)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 1");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotSetBlob {
                slot_id: 1,
                width: 32,
                height: 32,
                format: PixelFormat::Rgba8,
                sha256: sha32,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotSetBlob 1");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotSetBlob {
                slot_id: 2,
                width: 16,
                height: 16,
                format: PixelFormat::Rgba8,
                sha256: sha16,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotSetBlob 2");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetSurface {
                node_id: 2,
                z: 0,
                x: 50,
                y: 50,
                width: 16,
                height: 16,
                slot_id: 2,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetSurface 2");
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .expect("End frame 1");
    let _ = wait_for_frame_ops(&rx);

    // Frame 2 (v1): SlotUpdateRegion(slot 1, 0,0,8,8) + SlotClear(non-existent slot 999)
    // must remain a clean no-op without dirtying or opening a Fresco frame.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 2, 0)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 2");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotUpdateRegion {
                slot_id: 1,
                x: 0,
                y: 0,
                width: 8,
                height: 8,
                format: PixelFormat::Rgba8,
                pixels: vec![0x77u8; 8 * 8 * 4],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotUpdateRegion frame 2");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotClear { slot_id: 999 }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotClear nonexistent");
    bridge
        .handle_guest_message(GuestMessage::End { version: 2 }, &mem, Some(&mut out), now)
        .expect("End frame 2");
    let f2_ops = wait_for_frame_ops(&rx);
    assert_eq!(
        f2_ops.iter().filter(|m| m.op == control::OP_SCENE_FRAME_BEGIN).count(),
        0,
        "clearing non-existent slot must not start a Fresco frame"
    );
    assert_eq!(
        f2_ops.iter().filter(|m| m.op == control::OP_WINDOW_PRESENT).count(),
        0,
        "clearing non-existent slot must not force full present"
    );
    assert_eq!(
        f2_ops.iter().filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE).count(),
        1
    );

    // Frame 3 (multi-slot): SlotUpdateRegion(slot 1, 0,0,8,8) + SlotClear(slot 2)
    // -> begins == 1, ends == 1, BEGIN < NODE_CLEAR < END, full == 1, dmg == 0.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 3, 0)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 3");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotUpdateRegion {
                slot_id: 1,
                x: 0,
                y: 0,
                width: 8,
                height: 8,
                format: PixelFormat::Rgba8,
                pixels: vec![0x88u8; 8 * 8 * 4],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotUpdateRegion frame 3");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotClear { slot_id: 2 }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotClear slot 2");
    bridge
        .handle_guest_message(GuestMessage::End { version: 3 }, &mem, Some(&mut out), now)
        .expect("End frame 3");

    let f3_ops = wait_for_frame_ops(&rx);
    let f3_begins = f3_ops.iter().filter(|m| m.op == control::OP_SCENE_FRAME_BEGIN).count();
    let f3_ends = f3_ops.iter().filter(|m| m.op == control::OP_SCENE_FRAME_END).count();
    let f3_begin_pos = f3_ops.iter().position(|m| m.op == control::OP_SCENE_FRAME_BEGIN);
    let f3_clear_pos = f3_ops.iter().position(|m| m.op == control::OP_SCENE_NODE_CLEAR);
    let f3_end_pos = f3_ops.iter().position(|m| m.op == control::OP_SCENE_FRAME_END);
    assert_eq!(f3_begins, 1);
    assert_eq!(f3_ends, 1);
    assert!(
        f3_begin_pos < f3_clear_pos && f3_clear_pos < f3_end_pos,
        "OP_SCENE_NODE_CLEAR must be bracketed inside OP_SCENE_FRAME_BEGIN..END: begin={f3_begin_pos:?} clear={f3_clear_pos:?} end={f3_end_pos:?}"
    );
    assert_eq!(
        f3_ops.iter().filter(|m| m.op == control::OP_WINDOW_PRESENT).count(),
        1
    );
    assert_eq!(
        f3_ops.iter().filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE).count(),
        0
    );

    // Frame 4 (same-slot): SlotUpdateRegion(slot 1, 0,0,8,8) + SlotClear(slot 1)
    // -> begins == 1, ends == 1, BEGIN < NODE_CLEAR < END, full == 1, dmg == 0.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 4, 0)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 4");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotUpdateRegion {
                slot_id: 1,
                x: 0,
                y: 0,
                width: 8,
                height: 8,
                format: PixelFormat::Rgba8,
                pixels: vec![0x99u8; 8 * 8 * 4],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotUpdateRegion frame 4");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotClear { slot_id: 1 }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotClear slot 1");
    bridge
        .handle_guest_message(GuestMessage::End { version: 4 }, &mem, Some(&mut out), now)
        .expect("End frame 4");

    let f4_ops = wait_for_frame_ops(&rx);
    let f4_begins = f4_ops.iter().filter(|m| m.op == control::OP_SCENE_FRAME_BEGIN).count();
    let f4_ends = f4_ops.iter().filter(|m| m.op == control::OP_SCENE_FRAME_END).count();
    let f4_begin_pos = f4_ops.iter().position(|m| m.op == control::OP_SCENE_FRAME_BEGIN);
    let f4_clear_pos = f4_ops.iter().position(|m| m.op == control::OP_SCENE_NODE_CLEAR);
    let f4_end_pos = f4_ops.iter().position(|m| m.op == control::OP_SCENE_FRAME_END);
    assert_eq!(f4_begins, 1);
    assert_eq!(f4_ends, 1);
    assert!(
        f4_begin_pos < f4_clear_pos && f4_clear_pos < f4_end_pos,
        "same-slot SlotClear must bracket OP_SCENE_NODE_CLEAR inside BEGIN..END"
    );
    assert_eq!(
        f4_ops.iter().filter(|m| m.op == control::OP_WINDOW_PRESENT).count(),
        1
    );
    assert_eq!(
        f4_ops.iter().filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE).count(),
        0
    );

    // Frame 5-6 (v2 backing slot without auto-node): SlotClear clears slot without spurious
    // OP_SCENE_NODE_CLEAR or OP_SCENE_FRAME_BEGIN, and still forces full OP_WINDOW_PRESENT.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 5, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 5");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotSetBlob {
                slot_id: 3,
                width: 16,
                height: 16,
                format: PixelFormat::Rgba8,
                sha256: sha16,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotSetBlob 3");
    bridge
        .handle_guest_message(GuestMessage::End { version: 5 }, &mem, Some(&mut out), now)
        .expect("End frame 5");
    let _ = wait_for_frame_ops(&rx);

    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 6, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 6");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotClear { slot_id: 3 }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotClear v2 slot 3");
    bridge
        .handle_guest_message(GuestMessage::End { version: 6 }, &mem, Some(&mut out), now)
        .expect("End frame 6");
    let f6_ops = wait_for_frame_ops(&rx);
    assert_eq!(
        f6_ops.iter().filter(|m| m.op == control::OP_SCENE_NODE_CLEAR).count(),
        0,
        "v2 slot without auto-node must not emit spurious OP_SCENE_NODE_CLEAR"
    );
    assert_eq!(
        f6_ops.iter().filter(|m| m.op == control::OP_SLOT_CLEAR).count(),
        1
    );
    assert_eq!(
        f6_ops.iter().filter(|m| m.op == control::OP_WINDOW_PRESENT).count(),
        1
    );
    assert_eq!(
        f6_ops.iter().filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE).count(),
        0
    );

    drop(bridge);
    let _ = server_thread.join();
}

#[test]
fn slot_clear_followed_by_node_set_rect_rounded_uses_single_bracket() {
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let mem = SliceGuestMemory::default();
    let now = Instant::now();
    let mut out = Vec::new();

    // Frame 1 (v1): install slot 1 with auto-installed texture node.
    let rgba = vec![0x44u8; 32 * 32 * 4];
    let sha: [u8; 32] = Sha256::digest(&rgba).into();
    bridge
        .handle_guest_message(GuestMessage::Blob(rgba), &mem, Some(&mut out), now)
        .expect("Blob");
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, 0)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 1");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotSetBlob {
                slot_id: 1,
                width: 32,
                height: 32,
                format: PixelFormat::Rgba8,
                sha256: sha,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotSetBlob");
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .expect("End frame 1");
    let _ = wait_for_frame_ops(&rx);

    // Frame 2: SlotClear(slot 1 with auto-node) followed by NodeSetRectRounded(node 10)
    // must share a single OP_SCENE_FRAME_BEGIN..END bracket with BEGIN strictly before NODE_CLEAR.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 2, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 2");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotClear { slot_id: 1 }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotClear");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetRectRounded {
                node_id: 10,
                z: 0,
                x: 8.0,
                y: 8.0,
                w: 64.0,
                h: 32.0,
                radius: 6.0,
                rgba: [0x11, 0x22, 0x33, 0xFF],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetRectRounded");
    bridge
        .handle_guest_message(GuestMessage::End { version: 2 }, &mem, Some(&mut out), now)
        .expect("End frame 2");

    let f2_ops = wait_for_frame_ops(&rx);
    let begins = f2_ops.iter().filter(|m| m.op == control::OP_SCENE_FRAME_BEGIN).count();
    let ends = f2_ops.iter().filter(|m| m.op == control::OP_SCENE_FRAME_END).count();
    let begin_pos = f2_ops.iter().position(|m| m.op == control::OP_SCENE_FRAME_BEGIN);
    let clear_pos = f2_ops.iter().position(|m| m.op == control::OP_SCENE_NODE_CLEAR);
    let rect_pos = f2_ops.iter().position(|m| {
        m.op == control::OP_SCENE_NODE_SET
            && decode::<SceneNodeSetPayload>(&m.payload)
                .is_ok_and(|ns| ns.op_id == scene_ops::ATRIUM_CORE_RECT)
    });
    let end_pos = f2_ops.iter().position(|m| m.op == control::OP_SCENE_FRAME_END);
    assert_eq!(begins, 1, "must emit exactly one OP_SCENE_FRAME_BEGIN");
    assert_eq!(ends, 1, "must emit exactly one OP_SCENE_FRAME_END");
    assert!(
        begin_pos < clear_pos && clear_pos < rect_pos && rect_pos < end_pos,
        "expected BEGIN < NODE_CLEAR < RECT < END, got begin={begin_pos:?} clear={clear_pos:?} rect={rect_pos:?} end={end_pos:?}"
    );
    assert_eq!(
        f2_ops.iter().filter(|m| m.op == control::OP_WINDOW_PRESENT).count(),
        1
    );
    assert_eq!(
        f2_ops.iter().filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE).count(),
        0
    );

    drop(bridge);
    let _ = server_thread.join();
}

#[test]
fn shm_ring_resize_after_stretched_node_set_surface_forces_full_damage() {
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    bridge.set_shm_slots(true, 2);

    let mem = SliceGuestMemory {
        bytes: vec![0x5Au8; 32 * 32 * 4],
    };
    let now = Instant::now();
    let mut out = Vec::new();

    // Frame 1 (v1): initial 16x16 SHM ring install.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, 0)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 1");
    bridge
        .handle_guest_message(
            GuestMessage::ShmSurface(peregrinus_wire::ShmSurfaceDesc {
                slot_id: 1,
                width: 16,
                height: 16,
                stride: 16 * 4,
                format: PixelFormat::Rgba8,
                dmg_x: 0,
                dmg_y: 0,
                dmg_w: 16,
                dmg_h: 16,
                segments: vec![peregrinus_wire::GuestSgSeg {
                    gpa: 0,
                    len: 16 * 16 * 4,
                }],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("ShmSurface 16x16 frame 1");
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .expect("End frame 1");
    let _ = wait_for_frame_ops(&rx);

    // Grow-stretch case:
    // Frame 2 (v1): live-resize stretch of existing 16x16 slot to 32x32 via NodeSetSurface.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 2, 0)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 2");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetSurface {
                node_id: 1,
                z: 0,
                x: 0,
                y: 0,
                width: 32,
                height: 32,
                slot_id: 1,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetSurface grow 32x32");
    bridge
        .handle_guest_message(GuestMessage::End { version: 2 }, &mem, Some(&mut out), now)
        .expect("End frame 2");
    let _ = wait_for_frame_ops(&rx);

    // Frame 3 (v1): SHM ring reallocates to 32x32 with sub-rect damage (2,2,4,4).
    // Even though prev_installed_rect == new_installed_rect == (0,0,32,32), the resized ring
    // uploads full contents (`SlotSetShmPayload.damage == None`) and must present full damage
    // `(0, 0, 32, 32)` rather than scissoring to `(2, 2, 4, 4)`.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 3, 0)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 3");
    bridge
        .handle_guest_message(
            GuestMessage::ShmSurface(peregrinus_wire::ShmSurfaceDesc {
                slot_id: 1,
                width: 32,
                height: 32,
                stride: 32 * 4,
                format: PixelFormat::Rgba8,
                dmg_x: 2,
                dmg_y: 2,
                dmg_w: 4,
                dmg_h: 4,
                segments: vec![peregrinus_wire::GuestSgSeg {
                    gpa: 0,
                    len: 32 * 32 * 4,
                }],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("ShmSurface grow 32x32 frame 3");
    bridge
        .handle_guest_message(GuestMessage::End { version: 3 }, &mem, Some(&mut out), now)
        .expect("End frame 3");

    let f3_ops = wait_for_frame_ops(&rx);
    let f3_shm: Vec<fresco_protocol::SlotSetShmPayload> = f3_ops
        .iter()
        .filter(|m| m.op == control::OP_SLOT_SET_SHM)
        .map(|m| decode(&m.payload).expect("SlotSetShmPayload"))
        .collect();
    let f3_full = f3_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT)
        .count();
    let f3_dmg: Vec<(u32, u32, u32, u32)> = f3_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE)
        .map(|m| {
            let p: WindowPresentDamagePayload =
                decode(&m.payload).expect("WindowPresentDamagePayload");
            (p.damage.x, p.damage.y, p.damage.w, p.damage.h)
        })
        .collect();
    assert_eq!(f3_shm.len(), 1);
    assert_eq!(
        f3_shm[0].damage, None,
        "resized SHM ring must upload full frame (SlotSetShmPayload.damage == None)"
    );
    assert_eq!(f3_full, 0);
    assert_eq!(
        f3_dmg,
        vec![(0, 0, 32, 32)],
        "grow-resized SHM ring after stretched NodeSetSurface must present full (0,0,32,32) damage"
    );

    // Shrink-stretch case:
    // Frame 4 (v1): live-resize shrink of existing 32x32 slot to 16x16 via NodeSetSurface.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 4, 0)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 4");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetSurface {
                node_id: 1,
                z: 0,
                x: 0,
                y: 0,
                width: 16,
                height: 16,
                slot_id: 1,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetSurface shrink 16x16");
    bridge
        .handle_guest_message(GuestMessage::End { version: 4 }, &mem, Some(&mut out), now)
        .expect("End frame 4");
    let _ = wait_for_frame_ops(&rx);

    // Frame 5 (v1): SHM ring reallocates to 16x16 with sub-rect damage (2,2,4,4).
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 5, 0)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 5");
    bridge
        .handle_guest_message(
            GuestMessage::ShmSurface(peregrinus_wire::ShmSurfaceDesc {
                slot_id: 1,
                width: 16,
                height: 16,
                stride: 16 * 4,
                format: PixelFormat::Rgba8,
                dmg_x: 2,
                dmg_y: 2,
                dmg_w: 4,
                dmg_h: 4,
                segments: vec![peregrinus_wire::GuestSgSeg {
                    gpa: 0,
                    len: 16 * 16 * 4,
                }],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("ShmSurface shrink 16x16 frame 5");
    bridge
        .handle_guest_message(GuestMessage::End { version: 5 }, &mem, Some(&mut out), now)
        .expect("End frame 5");

    let f5_ops = wait_for_frame_ops(&rx);
    let f5_shm: Vec<fresco_protocol::SlotSetShmPayload> = f5_ops
        .iter()
        .filter(|m| m.op == control::OP_SLOT_SET_SHM)
        .map(|m| decode(&m.payload).expect("SlotSetShmPayload"))
        .collect();
    let f5_full = f5_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT)
        .count();
    let f5_dmg: Vec<(u32, u32, u32, u32)> = f5_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE)
        .map(|m| {
            let p: WindowPresentDamagePayload =
                decode(&m.payload).expect("WindowPresentDamagePayload");
            (p.damage.x, p.damage.y, p.damage.w, p.damage.h)
        })
        .collect();
    assert_eq!(f5_shm.len(), 1);
    assert_eq!(
        f5_shm[0].damage, None,
        "shrunk SHM ring must upload full frame (SlotSetShmPayload.damage == None)"
    );
    assert_eq!(f5_full, 0);
    assert_eq!(
        f5_dmg,
        vec![(0, 0, 16, 16)],
        "shrink-resized SHM ring after shrunk NodeSetSurface must present full (0,0,16,16) damage"
    );

    drop(bridge);
    let _ = server_thread.join();
}

// ---------------------------------------------------------------------------
// 14. M1 Iteration 6 Regression Tests (`tiled <-> SHM` Same-Slot Retirement)
// ---------------------------------------------------------------------------

#[test]
fn tiled_to_shm_retires_stale_node_slot_prevents_splitbrain_and_cache_clobber() {
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let now = Instant::now();
    let mut out = Vec::new();

    // Frame 1 (v1, tiled): upload 32x32 solid RED surface into slot 1.
    let mut red = Vec::with_capacity(32 * 32 * 4);
    for _ in 0..(32 * 32) {
        red.extend_from_slice(&[255, 0, 0, 255]);
    }
    let red_sha: [u8; 32] = Sha256::digest(&red).into();
    let empty_mem = SliceGuestMemory::default();
    bridge
        .handle_guest_message(GuestMessage::Blob(red), &empty_mem, Some(&mut out), now)
        .expect("Blob red");
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, 0)),
            &empty_mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 1");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotSetBlob {
                slot_id: 1,
                width: 32,
                height: 32,
                format: PixelFormat::Rgba8,
                sha256: red_sha,
            }),
            &empty_mem,
            Some(&mut out),
            now,
        )
        .expect("SlotSetBlob red");
    bridge
        .handle_guest_message(
            GuestMessage::End { version: 1 },
            &empty_mem,
            Some(&mut out),
            now,
        )
        .expect("End frame 1");

    let f1_ops = wait_for_frame_ops(&rx);
    let f1_textures: Vec<(u32, TextureParams)> = f1_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .filter_map(|m| {
            let ns: SceneNodeSetPayload = decode(&m.payload).ok()?;
            if ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE {
                let tp: TextureParams = decode(&ns.params).ok()?;
                Some((ns.node_id, tp))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(f1_textures.len(), 1);
    let (old_tiled_fnode, old_tiled_fslot) = (f1_textures[0].0, f1_textures[0].1.slot_id);
    assert_eq!(bridge.texture_used_bytes(), 32 * 32 * 4);

    // Enable SHM slots for subsequent frames on the same guest slot 1.
    bridge.set_shm_slots(true, 2);

    // Fail-closed budget check: an oversized SHM switch (4096x4096x4x2 = 128 MiB > 96 MiB)
    // must fail BEFORE retiring the existing tiled slot or mutating TextureBudget.
    let huge_rgba = vec![0u8; 4096 * 4096 * 4];
    let budget_err = bridge.upload_rgba_shm_surface(1, 1, 4096, 4096, huge_rgba, None);
    assert!(
        matches!(budget_err, Err(BridgeError::TextureBudgetExceeded { .. })),
        "oversized tiled -> SHM switch must fail with TextureBudgetExceeded, got {budget_err:?}"
    );
    assert_eq!(
        bridge.texture_used_bytes(),
        32 * 32 * 4,
        "failed tiled -> SHM budget reservation must leave existing tiled budget intact"
    );
    let stray = drain_recorded(&rx);
    assert!(
        stray.is_empty(),
        "failed tiled -> SHM budget reservation must not emit Fresco clears: {stray:?}"
    );

    // Frame 2 (v1, SHM): switch slot 1 from tiled to SHM with solid BLUE and sub-rect damage.
    let mut blue = Vec::with_capacity(32 * 32 * 4);
    for _ in 0..(32 * 32) {
        blue.extend_from_slice(&[0, 0, 255, 255]);
    }
    let blue_mem = SliceGuestMemory { bytes: blue };
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 2, 0)),
            &blue_mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 2");
    bridge
        .handle_guest_message(
            GuestMessage::ShmSurface(peregrinus_wire::ShmSurfaceDesc {
                slot_id: 1,
                width: 32,
                height: 32,
                stride: 32 * 4,
                format: PixelFormat::Rgba8,
                dmg_x: 2,
                dmg_y: 2,
                dmg_w: 4,
                dmg_h: 4,
                segments: vec![peregrinus_wire::GuestSgSeg {
                    gpa: 0,
                    len: 32 * 32 * 4,
                }],
            }),
            &blue_mem,
            Some(&mut out),
            now,
        )
        .expect("ShmSurface blue frame 2");
    bridge
        .handle_guest_message(
            GuestMessage::End { version: 2 },
            &blue_mem,
            Some(&mut out),
            now,
        )
        .expect("End frame 2");

    let f2_ops = wait_for_frame_ops(&rx);
    let f2_begins = f2_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_FRAME_BEGIN)
        .count();
    let f2_ends = f2_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_FRAME_END)
        .count();
    let f2_begin_pos = f2_ops
        .iter()
        .position(|m| m.op == control::OP_SCENE_FRAME_BEGIN);
    let f2_end_pos = f2_ops
        .iter()
        .position(|m| m.op == control::OP_SCENE_FRAME_END);
    let f2_node_clears: Vec<(usize, u32)> = f2_ops
        .iter()
        .enumerate()
        .filter(|(_, m)| m.op == control::OP_SCENE_NODE_CLEAR)
        .map(|(i, m)| {
            let p: SceneNodeClearPayload = decode(&m.payload).expect("SceneNodeClearPayload");
            (i, p.node_id)
        })
        .collect();
    let f2_slot_clears: Vec<(usize, u32)> = f2_ops
        .iter()
        .enumerate()
        .filter(|(_, m)| m.op == control::OP_SLOT_CLEAR)
        .map(|(i, m)| {
            let p: fresco_protocol::SlotClearPayload =
                decode(&m.payload).expect("SlotClearPayload");
            (i, p.slot_id)
        })
        .collect();
    let f2_shm: Vec<fresco_protocol::SlotSetShmPayload> = f2_ops
        .iter()
        .filter(|m| m.op == control::OP_SLOT_SET_SHM)
        .map(|m| decode(&m.payload).expect("SlotSetShmPayload"))
        .collect();
    let f2_textures: Vec<(u32, TextureParams)> = f2_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .filter_map(|m| {
            let ns: SceneNodeSetPayload = decode(&m.payload).ok()?;
            if ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE {
                let tp: TextureParams = decode(&ns.params).ok()?;
                Some((ns.node_id, tp))
            } else {
                None
            }
        })
        .collect();
    let f2_full = f2_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT)
        .count();
    let f2_dmg = f2_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE)
        .count();

    assert_eq!(f2_begins, 1, "tiled -> SHM must open a single scene frame");
    assert_eq!(f2_ends, 1, "tiled -> SHM must close a single scene frame");
    assert_eq!(
        f2_node_clears.iter().map(|&(_, id)| id).collect::<Vec<_>>(),
        vec![old_tiled_fnode],
        "tiled -> SHM must emit OP_SCENE_NODE_CLEAR for retired tiled node"
    );
    assert_eq!(
        f2_slot_clears.iter().map(|&(_, id)| id).collect::<Vec<_>>(),
        vec![old_tiled_fslot],
        "tiled -> SHM must emit OP_SLOT_CLEAR for retired tiled slot"
    );
    assert!(
        f2_begin_pos < Some(f2_node_clears[0].0)
            && Some(f2_node_clears[0].0) < f2_end_pos
            && f2_begin_pos < Some(f2_slot_clears[0].0)
            && Some(f2_slot_clears[0].0) < f2_end_pos,
        "stale tiled node/slot clears must execute inside single BEGIN..END"
    );
    assert_eq!(f2_shm.len(), 1);
    assert_eq!(f2_shm[0].damage, None);
    assert_eq!(f2_textures.len(), 1);
    let (active_shm_fnode, active_shm_fslot) = (f2_textures[0].0, f2_textures[0].1.slot_id);
    assert_ne!(active_shm_fnode, old_tiled_fnode);
    assert_ne!(active_shm_fslot, old_tiled_fslot);
    assert_eq!(f2_shm[0].slot_id, active_shm_fslot);
    assert_eq!(f2_full, 1, "tiled -> SHM must emit full OP_WINDOW_PRESENT");
    assert_eq!(f2_dmg, 0);
    assert_eq!(bridge.texture_used_bytes(), 32 * 32 * 4 * 2);

    // Frame 3 (v1): NodeSetSurface(10, 12, 32, 32, slot=1) must update the ACTIVE SHM
    // (node, slot), never the retired tiled (node, slot).
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 3, 0)),
            &blue_mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 3");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetSurface {
                node_id: 1,
                z: 0,
                x: 10,
                y: 12,
                width: 32,
                height: 32,
                slot_id: 1,
            }),
            &blue_mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetSurface frame 3");
    bridge
        .handle_guest_message(
            GuestMessage::End { version: 3 },
            &blue_mem,
            Some(&mut out),
            now,
        )
        .expect("End frame 3");

    let f3_ops = wait_for_frame_ops(&rx);
    let f3_textures: Vec<(u32, TextureParams)> = f3_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .filter_map(|m| {
            let ns: SceneNodeSetPayload = decode(&m.payload).ok()?;
            if ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE {
                let tp: TextureParams = decode(&ns.params).ok()?;
                Some((ns.node_id, tp))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(f3_textures.len(), 1);
    assert_eq!(
        f3_textures[0].0, active_shm_fnode,
        "NodeSetSurface after tiled -> SHM must target active SHM node, not retired tiled node"
    );
    assert_eq!(
        f3_textures[0].1.slot_id, active_shm_fslot,
        "NodeSetSurface after tiled -> SHM must target active SHM slot, not retired tiled slot"
    );
    assert_eq!(f3_textures[0].1.x, 10.0);
    assert_eq!(f3_textures[0].1.y, 12.0);
    assert_eq!(f3_textures[0].1.w, 32.0);
    assert_eq!(f3_textures[0].1.h, 32.0);

    // Frame 4: subsequent SlotUpdateRegion(slot=1, 0,0,1,1, GREEN) must fail closed rather
    // than silently clobbering Frame 2's BLUE SHM ring with stale Frame 1 RED rgba_cache.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 4, 0)),
            &blue_mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 4");
    let patch_res = bridge.handle_guest_message(
        make_op(SceneOp::SlotUpdateRegion {
            slot_id: 1,
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            format: PixelFormat::Rgba8,
            pixels: vec![0, 255, 0, 255],
        }),
        &blue_mem,
        Some(&mut out),
        now,
    );
    assert!(
        matches!(patch_res, Err(BridgeError::Invalid(_))),
        "SlotUpdateRegion on SHM-switched slot must fail closed (stale rgba_cache removed), got {patch_res:?}"
    );
    let f4_stray = drain_recorded(&rx);
    assert!(
        !f4_stray.iter().any(|m| {
            m.op == control::OP_SLOT_SET_SHM || m.op == control::OP_SLOT_UPDATE_REGION
        }),
        "rejected SlotUpdateRegion must not clobber SHM ring or emit slot updates"
    );

    drop(bridge);
    let _ = server_thread.join();
}

#[test]
fn tiled_v1_to_shm_v2_clears_ghost_node_and_shm_to_tiled_retires_for_texture_xf() {
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let now = Instant::now();
    let mut out = Vec::new();

    // Part A: v1 tiled SlotSetBlob(slot=1) -> enable SHM -> v2 FEATURE_SCENE_V2 ShmSurface(slot=1)
    // + NodeSetRectRounded must clear the old v1 tiled ATRIUM_CORE_TEXTURE node & slot inside
    // a single BEGIN..END bracket (zero ghost node).
    let tiled_pixels = vec![0xAAu8; 32 * 32 * 4];
    let tiled_sha: [u8; 32] = Sha256::digest(&tiled_pixels).into();
    let empty_mem = SliceGuestMemory::default();
    bridge
        .handle_guest_message(
            GuestMessage::Blob(tiled_pixels.clone()),
            &empty_mem,
            Some(&mut out),
            now,
        )
        .expect("Blob tiled");
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, 0)),
            &empty_mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 1");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotSetBlob {
                slot_id: 1,
                width: 32,
                height: 32,
                format: PixelFormat::Rgba8,
                sha256: tiled_sha,
            }),
            &empty_mem,
            Some(&mut out),
            now,
        )
        .expect("SlotSetBlob v1");
    bridge
        .handle_guest_message(
            GuestMessage::End { version: 1 },
            &empty_mem,
            Some(&mut out),
            now,
        )
        .expect("End frame 1");

    let f1_ops = wait_for_frame_ops(&rx);
    let f1_textures: Vec<(u32, TextureParams)> = f1_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .filter_map(|m| {
            let ns: SceneNodeSetPayload = decode(&m.payload).ok()?;
            if ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE {
                let tp: TextureParams = decode(&ns.params).ok()?;
                Some((ns.node_id, tp))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(f1_textures.len(), 1);
    let (v1_tiled_fnode, v1_tiled_fslot) = (f1_textures[0].0, f1_textures[0].1.slot_id);

    bridge.set_shm_slots(true, 2);
    let shm_mem = SliceGuestMemory {
        bytes: vec![0xBBu8; 32 * 32 * 4],
    };
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 2, FEATURE_SCENE_V2)),
            &shm_mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 2 v2");
    bridge
        .handle_guest_message(
            GuestMessage::ShmSurface(peregrinus_wire::ShmSurfaceDesc {
                slot_id: 1,
                width: 32,
                height: 32,
                stride: 32 * 4,
                format: PixelFormat::Rgba8,
                dmg_x: 0,
                dmg_y: 0,
                dmg_w: 32,
                dmg_h: 32,
                segments: vec![peregrinus_wire::GuestSgSeg {
                    gpa: 0,
                    len: 32 * 32 * 4,
                }],
            }),
            &shm_mem,
            Some(&mut out),
            now,
        )
        .expect("ShmSurface v2 frame 2");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetRectRounded {
                node_id: 10,
                z: 0,
                x: 4.0,
                y: 4.0,
                w: 40.0,
                h: 24.0,
                radius: 6.0,
                rgba: [0x20, 0x40, 0x80, 0xFF],
            }),
            &shm_mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetRectRounded frame 2");
    bridge
        .handle_guest_message(
            GuestMessage::End { version: 2 },
            &shm_mem,
            Some(&mut out),
            now,
        )
        .expect("End frame 2");

    let f2_ops = wait_for_frame_ops(&rx);
    let f2_begins = f2_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_FRAME_BEGIN)
        .count();
    let f2_ends = f2_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_FRAME_END)
        .count();
    let f2_begin_pos = f2_ops
        .iter()
        .position(|m| m.op == control::OP_SCENE_FRAME_BEGIN);
    let f2_end_pos = f2_ops
        .iter()
        .position(|m| m.op == control::OP_SCENE_FRAME_END);
    let f2_node_clears: Vec<(usize, u32)> = f2_ops
        .iter()
        .enumerate()
        .filter(|(_, m)| m.op == control::OP_SCENE_NODE_CLEAR)
        .map(|(i, m)| {
            let p: SceneNodeClearPayload = decode(&m.payload).expect("SceneNodeClearPayload");
            (i, p.node_id)
        })
        .collect();
    let f2_slot_clears: Vec<(usize, u32)> = f2_ops
        .iter()
        .enumerate()
        .filter(|(_, m)| m.op == control::OP_SLOT_CLEAR)
        .map(|(i, m)| {
            let p: fresco_protocol::SlotClearPayload =
                decode(&m.payload).expect("SlotClearPayload");
            (i, p.slot_id)
        })
        .collect();
    let f2_tex_nodes = f2_ops
        .iter()
        .filter(|m| {
            m.op == control::OP_SCENE_NODE_SET
                && decode::<SceneNodeSetPayload>(&m.payload)
                    .is_ok_and(|ns| ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE)
        })
        .count();
    assert_eq!(f2_begins, 1);
    assert_eq!(f2_ends, 1);
    assert_eq!(
        f2_node_clears.iter().map(|&(_, id)| id).collect::<Vec<_>>(),
        vec![v1_tiled_fnode],
        "v1 tiled -> v2 SHM must clear stale v1 ATRIUM_CORE_TEXTURE ghost node"
    );
    assert_eq!(
        f2_slot_clears.iter().map(|&(_, id)| id).collect::<Vec<_>>(),
        vec![v1_tiled_fslot],
        "v1 tiled -> v2 SHM must clear stale v1 tiled slot"
    );
    assert!(
        f2_begin_pos < Some(f2_node_clears[0].0)
            && Some(f2_node_clears[0].0) < f2_end_pos
            && f2_begin_pos < Some(f2_slot_clears[0].0)
            && Some(f2_slot_clears[0].0) < f2_end_pos,
        "v1 tiled -> v2 SHM clears must stay inside single BEGIN..END"
    );
    assert_eq!(
        f2_tex_nodes, 0,
        "v2 SHM frame must not install default ATRIUM_CORE_TEXTURE node"
    );
    assert_eq!(
        f2_ops
            .iter()
            .filter(|m| m.op == control::OP_WINDOW_PRESENT)
            .count(),
        1
    );

    // Part B: SHM (with installed auto-node) -> disable SHM -> tiled SlotSetBlob(slot=1)
    // -> v2 NodeSetTextureXf(slot=1) must retire the old SHM node & slot and bind the
    // ACTIVE tiled fresco slot (not the stale SHM fresco slot).
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 3, 0)),
            &shm_mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 3 v1 SHM");
    bridge
        .handle_guest_message(
            GuestMessage::ShmSurface(peregrinus_wire::ShmSurfaceDesc {
                slot_id: 1,
                width: 32,
                height: 32,
                stride: 32 * 4,
                format: PixelFormat::Rgba8,
                dmg_x: 0,
                dmg_y: 0,
                dmg_w: 32,
                dmg_h: 32,
                segments: vec![peregrinus_wire::GuestSgSeg {
                    gpa: 0,
                    len: 32 * 32 * 4,
                }],
            }),
            &shm_mem,
            Some(&mut out),
            now,
        )
        .expect("ShmSurface v1 frame 3");
    bridge
        .handle_guest_message(
            GuestMessage::End { version: 3 },
            &shm_mem,
            Some(&mut out),
            now,
        )
        .expect("End frame 3");

    let f3_ops = wait_for_frame_ops(&rx);
    let f3_textures: Vec<(u32, TextureParams)> = f3_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .filter_map(|m| {
            let ns: SceneNodeSetPayload = decode(&m.payload).ok()?;
            if ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE {
                let tp: TextureParams = decode(&ns.params).ok()?;
                Some((ns.node_id, tp))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(f3_textures.len(), 1);
    let (stale_shm_fnode, stale_shm_fslot) = (f3_textures[0].0, f3_textures[0].1.slot_id);

    // Disable SHM and switch slot 1 back to tiled via SlotSetBlob.
    bridge.set_shm_slots(false, 2);
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 4, 0)),
            &empty_mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 4 tiled");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotSetBlob {
                slot_id: 1,
                width: 32,
                height: 32,
                format: PixelFormat::Rgba8,
                sha256: tiled_sha,
            }),
            &empty_mem,
            Some(&mut out),
            now,
        )
        .expect("SlotSetBlob frame 4");
    bridge
        .handle_guest_message(
            GuestMessage::End { version: 4 },
            &empty_mem,
            Some(&mut out),
            now,
        )
        .expect("End frame 4");

    let f4_ops = wait_for_frame_ops(&rx);
    let f4_begins = f4_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_FRAME_BEGIN)
        .count();
    let f4_ends = f4_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_FRAME_END)
        .count();
    let f4_begin_pos = f4_ops
        .iter()
        .position(|m| m.op == control::OP_SCENE_FRAME_BEGIN);
    let f4_end_pos = f4_ops
        .iter()
        .position(|m| m.op == control::OP_SCENE_FRAME_END);
    let f4_node_clears: Vec<(usize, u32)> = f4_ops
        .iter()
        .enumerate()
        .filter(|(_, m)| m.op == control::OP_SCENE_NODE_CLEAR)
        .map(|(i, m)| {
            let p: SceneNodeClearPayload = decode(&m.payload).expect("SceneNodeClearPayload");
            (i, p.node_id)
        })
        .collect();
    let f4_slot_clears: Vec<(usize, u32)> = f4_ops
        .iter()
        .enumerate()
        .filter(|(_, m)| m.op == control::OP_SLOT_CLEAR)
        .map(|(i, m)| {
            let p: fresco_protocol::SlotClearPayload =
                decode(&m.payload).expect("SlotClearPayload");
            (i, p.slot_id)
        })
        .collect();
    let f4_textures: Vec<(u32, TextureParams)> = f4_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .filter_map(|m| {
            let ns: SceneNodeSetPayload = decode(&m.payload).ok()?;
            if ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE {
                let tp: TextureParams = decode(&ns.params).ok()?;
                Some((ns.node_id, tp))
            } else {
                None
            }
        })
        .collect();

    assert_eq!(f4_begins, 1);
    assert_eq!(f4_ends, 1);
    assert_eq!(
        f4_node_clears.iter().map(|&(_, id)| id).collect::<Vec<_>>(),
        vec![stale_shm_fnode],
        "SHM -> tiled must emit OP_SCENE_NODE_CLEAR for retired SHM auto-node"
    );
    assert_eq!(
        f4_slot_clears.iter().map(|&(_, id)| id).collect::<Vec<_>>(),
        vec![stale_shm_fslot],
        "SHM -> tiled must emit OP_SLOT_CLEAR for retired SHM slot"
    );
    assert!(
        f4_begin_pos < Some(f4_node_clears[0].0)
            && Some(f4_node_clears[0].0) < f4_end_pos
            && f4_begin_pos < Some(f4_slot_clears[0].0)
            && Some(f4_slot_clears[0].0) < f4_end_pos,
        "SHM -> tiled clears must execute inside single BEGIN..END"
    );
    assert_eq!(f4_textures.len(), 1);
    let active_tiled_fslot = f4_textures[0].1.slot_id;
    assert_ne!(active_tiled_fslot, stale_shm_fslot);
    assert_eq!(
        f4_ops
            .iter()
            .filter(|m| m.op == control::OP_WINDOW_PRESENT)
            .count(),
        1,
        "SHM -> tiled must emit full OP_WINDOW_PRESENT"
    );
    assert_eq!(
        f4_ops
            .iter()
            .filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE)
            .count(),
        0
    );
    assert_eq!(bridge.texture_used_bytes(), 32 * 32 * 4);

    // Frame 5 (v2): NodeSetTextureXf(slot=1) must resolve to active_tiled_fslot, NOT stale_shm_fslot.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 5, FEATURE_SCENE_V2)),
            &empty_mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 5 v2");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetTextureXf {
                node_id: 20,
                slot_id: 1,
                transform: [1.0, 0.0, 0.0, 1.0, 8.0, 12.0],
                w: 32.0,
                h: 32.0,
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                opacity: 1.0,
                clip: None,
            }),
            &empty_mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetTextureXf frame 5");
    bridge
        .handle_guest_message(
            GuestMessage::End { version: 5 },
            &empty_mem,
            Some(&mut out),
            now,
        )
        .expect("End frame 5");

    let f5_ops = wait_for_frame_ops(&rx);
    let f5_txf: Vec<TextureXfParams> = f5_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .filter_map(|m| {
            let ns: SceneNodeSetPayload = decode(&m.payload).ok()?;
            if ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE_XF {
                decode(&ns.params).ok()
            } else {
                None
            }
        })
        .collect();
    assert_eq!(f5_txf.len(), 1);
    assert_eq!(
        f5_txf[0].slot_id, active_tiled_fslot,
        "NodeSetTextureXf after SHM -> tiled must bind active tiled slot, not retired SHM slot"
    );

    // Also verify v1 SHM (with auto-node) -> v2 tiled (install_default_node == false)
    // opens a Fresco frame and clears the old SHM auto-node & slot cleanly.
    bridge.set_shm_slots(true, 2);
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 6, 0)),
            &shm_mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 6 v1 SHM");
    bridge
        .handle_guest_message(
            GuestMessage::ShmSurface(peregrinus_wire::ShmSurfaceDesc {
                slot_id: 2,
                width: 32,
                height: 32,
                stride: 32 * 4,
                format: PixelFormat::Rgba8,
                dmg_x: 0,
                dmg_y: 0,
                dmg_w: 32,
                dmg_h: 32,
                segments: vec![peregrinus_wire::GuestSgSeg {
                    gpa: 0,
                    len: 32 * 32 * 4,
                }],
            }),
            &shm_mem,
            Some(&mut out),
            now,
        )
        .expect("ShmSurface slot 2 frame 6");
    bridge
        .handle_guest_message(
            GuestMessage::End { version: 6 },
            &shm_mem,
            Some(&mut out),
            now,
        )
        .expect("End frame 6");
    let f6_ops = wait_for_frame_ops(&rx);
    let f6_textures: Vec<(u32, TextureParams)> = f6_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .filter_map(|m| {
            let ns: SceneNodeSetPayload = decode(&m.payload).ok()?;
            if ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE {
                let tp: TextureParams = decode(&ns.params).ok()?;
                Some((ns.node_id, tp))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(f6_textures.len(), 1);
    let (slot2_shm_fnode, slot2_shm_fslot) = (f6_textures[0].0, f6_textures[0].1.slot_id);

    bridge.set_shm_slots(false, 2);
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 7, FEATURE_SCENE_V2)),
            &empty_mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 7 v2 tiled");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotSetBlob {
                slot_id: 2,
                width: 32,
                height: 32,
                format: PixelFormat::Rgba8,
                sha256: tiled_sha,
            }),
            &empty_mem,
            Some(&mut out),
            now,
        )
        .expect("SlotSetBlob v2 slot 2");
    bridge
        .handle_guest_message(
            GuestMessage::End { version: 7 },
            &empty_mem,
            Some(&mut out),
            now,
        )
        .expect("End frame 7");

    let f7_ops = wait_for_frame_ops(&rx);
    let f7_begin_pos = f7_ops
        .iter()
        .position(|m| m.op == control::OP_SCENE_FRAME_BEGIN);
    let f7_end_pos = f7_ops
        .iter()
        .position(|m| m.op == control::OP_SCENE_FRAME_END);
    let f7_node_clears: Vec<(usize, u32)> = f7_ops
        .iter()
        .enumerate()
        .filter(|(_, m)| m.op == control::OP_SCENE_NODE_CLEAR)
        .map(|(i, m)| {
            let p: SceneNodeClearPayload = decode(&m.payload).expect("SceneNodeClearPayload");
            (i, p.node_id)
        })
        .collect();
    let f7_slot_clears: Vec<(usize, u32)> = f7_ops
        .iter()
        .enumerate()
        .filter(|(_, m)| m.op == control::OP_SLOT_CLEAR)
        .map(|(i, m)| {
            let p: fresco_protocol::SlotClearPayload =
                decode(&m.payload).expect("SlotClearPayload");
            (i, p.slot_id)
        })
        .collect();
    assert_eq!(
        f7_node_clears.iter().map(|&(_, id)| id).collect::<Vec<_>>(),
        vec![slot2_shm_fnode],
        "v1 SHM -> v2 tiled must clear stale SHM auto-node"
    );
    assert_eq!(
        f7_slot_clears.iter().map(|&(_, id)| id).collect::<Vec<_>>(),
        vec![slot2_shm_fslot],
        "v1 SHM -> v2 tiled must clear stale SHM slot"
    );
    assert!(
        f7_begin_pos < Some(f7_node_clears[0].0)
            && Some(f7_node_clears[0].0) < f7_end_pos
            && f7_begin_pos < Some(f7_slot_clears[0].0)
            && Some(f7_slot_clears[0].0) < f7_end_pos,
        "v1 SHM -> v2 tiled clears must execute inside single BEGIN..END"
    );

    drop(bridge);
    let _ = server_thread.join();
}

#[test]
fn slot_update_region_budget_failure_preserves_rgba_cache_and_pixel_contents() {
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let mem = SliceGuestMemory::default();
    let now = Instant::now();
    let mut out = Vec::new();

    const W: u32 = 4096;
    const H: u32 = 3200;
    const EXPECTED_BYTES: u64 = (W as u64) * (H as u64) * 4; // 52_428_800 (50 MiB)
    const RED: [u8; 4] = [255, 0, 0, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    const WHITE: [u8; 4] = [255, 255, 255, 255];

    // 1. Bind a 50 MiB tiled slot (4096x3200, filled with RED).
    let mut red_surface = vec![0u8; EXPECTED_BYTES as usize];
    for px in red_surface.as_chunks_mut::<4>().0 {
        px.copy_from_slice(&RED);
    }
    bridge
        .upload_rgba_surface(1, 1, W, H, red_surface, None)
        .expect("initial 50 MiB tiled upload");
    assert_eq!(bridge.texture_used_bytes(), EXPECTED_BYTES);

    // Wait for initial upload's OP_SCENE_FRAME_END so the channel is drained cleanly.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_end = false;
    while Instant::now() < deadline && !saw_end {
        for item in drain_recorded(&rx) {
            if item.op == control::OP_SCENE_FRAME_END {
                saw_end = true;
            }
        }
        if !saw_end {
            thread::sleep(Duration::from_millis(5));
        }
    }
    assert!(saw_end, "expected OP_SCENE_FRAME_END for initial 50 MiB upload");

    // 2. Switch to 2-buffer SHM ring (100 MiB > 96 MiB TextureBudget).
    bridge.set_shm_slots(true, 2);

    // 3. Begin -> SlotUpdateRegion(slot=1, x=0, y=0, w=2, h=2, GREEN) must fail closed
    //    with TextureBudgetExceeded, leaving budget intact and emitting zero Fresco clears.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, 0)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 1");
    let mut green_2x2 = Vec::with_capacity(2 * 2 * 4);
    for _ in 0..4 {
        green_2x2.extend_from_slice(&GREEN);
    }
    let failed = bridge.handle_guest_message(
        make_op(SceneOp::SlotUpdateRegion {
            slot_id: 1,
            x: 0,
            y: 0,
            width: 2,
            height: 2,
            format: PixelFormat::Rgba8,
            pixels: green_2x2,
        }),
        &mem,
        Some(&mut out),
        now,
    );
    assert!(
        matches!(failed, Err(BridgeError::TextureBudgetExceeded { .. })),
        "expected TextureBudgetExceeded on 100 MiB SHM ring via SlotUpdateRegion, got {failed:?}"
    );
    assert_eq!(
        bridge.texture_used_bytes(),
        EXPECTED_BYTES,
        "failed tiled->SHM SlotUpdateRegion must preserve tiled TextureBudget"
    );
    thread::sleep(Duration::from_millis(20));
    let failed_ops = drain_recorded(&rx);
    assert_eq!(
        failed_ops
            .iter()
            .filter(|m| m.op == control::OP_SLOT_CLEAR || m.op == control::OP_SCENE_NODE_CLEAR)
            .count(),
        0,
        "failed tiled->SHM SlotUpdateRegion must emit zero Fresco clears"
    );

    // 4. Revert to tiled mode and send Begin -> SlotUpdateRegion(slot=1, x=2, y=0, w=1, h=1, BLUE) -> End.
    //    Must succeed (proving w.rgba_cache survived!), emit 1 OP_SLOT_UPDATE_REGION,
    //    and present scissored damage (2, 0, 1, 1).
    bridge.set_shm_slots(false, 2);
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 2, 0)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 2");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotUpdateRegion {
                slot_id: 1,
                x: 2,
                y: 0,
                width: 1,
                height: 1,
                format: PixelFormat::Rgba8,
                pixels: BLUE.to_vec(),
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotUpdateRegion after failed tiled->SHM budget exhaustion must succeed");
    bridge
        .handle_guest_message(
            GuestMessage::End { version: 2 },
            &mem,
            Some(&mut out),
            now,
        )
        .expect("End frame 2");

    let f2_ops = wait_for_frame_ops(&rx);
    let f2_region_updates: Vec<fresco_protocol::SlotUpdateRegionPayload> = f2_ops
        .iter()
        .filter(|m| m.op == control::OP_SLOT_UPDATE_REGION)
        .map(|m| decode(&m.payload).expect("decode SlotUpdateRegionPayload"))
        .collect();
    assert_eq!(
        f2_region_updates.len(),
        1,
        "expected exactly 1 OP_SLOT_UPDATE_REGION on surviving tiled slot"
    );
    assert_eq!(f2_region_updates[0].dst_x, 2);
    assert_eq!(f2_region_updates[0].dst_y, 0);
    assert_eq!(f2_region_updates[0].width, 1);
    assert_eq!(f2_region_updates[0].height, 1);
    assert_eq!(f2_region_updates[0].bytes, BLUE);

    let f2_dmgs: Vec<(u32, u32, u32, u32)> = f2_ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE)
        .map(|m| {
            let d: WindowPresentDamagePayload =
                decode(&m.payload).expect("decode WindowPresentDamagePayload");
            (d.damage.x, d.damage.y, d.damage.w, d.damage.h)
        })
        .collect();
    assert_eq!(f2_dmgs, vec![(2, 0, 1, 1)]);
    assert_eq!(
        f2_ops
            .iter()
            .filter(|m| m.op == control::OP_WINDOW_PRESENT)
            .count(),
        0
    );

    // 5. Force a full tiled rebind from w.rgba_cache by switching to FEATURE_SCENE_V2
    //    (auto_node_installed: true -> false) with SlotUpdateRegion(0, 0, 1, 1, WHITE).
    //    Inspect band 0's uploaded CAS hash in OP_SLOT_SET to prove pixel-exact rollback:
    //    (0,0)=WHITE, (2,0)=BLUE, and (1,0)/(0,1)/(1,1) are still original RED (NOT failed GREEN!).
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 3, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin frame 3 v2");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotUpdateRegion {
                slot_id: 1,
                x: 0,
                y: 0,
                width: 1,
                height: 1,
                format: PixelFormat::Rgba8,
                pixels: WHITE.to_vec(),
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotUpdateRegion v2 full rebind");
    bridge
        .handle_guest_message(
            GuestMessage::End { version: 3 },
            &mem,
            Some(&mut out),
            now,
        )
        .expect("End frame 3 v2");

    let f3_ops = wait_for_frame_ops(&rx);
    let f3_slot_sets: Vec<fresco_protocol::SlotSetPayload> = f3_ops
        .iter()
        .filter(|m| m.op == control::OP_SLOT_SET)
        .map(|m| decode(&m.payload).expect("decode SlotSetPayload"))
        .collect();
    assert!(
        !f3_slot_sets.is_empty(),
        "v1->v2 SlotUpdateRegion must trigger full tiled OP_SLOT_SET rebind"
    );
    let band0_h = match f3_slot_sets[0].kind {
        fresco_protocol::SlotKind::Texture(desc) => {
            assert_eq!(desc.width, W);
            desc.height
        }
    };
    let row_bytes = (W as usize) * 4;
    let mut expected_band0 = vec![0u8; (band0_h as usize) * row_bytes];
    for px in expected_band0.as_chunks_mut::<4>().0 {
        px.copy_from_slice(&RED);
    }
    // (0, 0) = WHITE (frame 3), (2, 0) = BLUE (frame 2); (1, 0), (0, 1), (1, 1) MUST remain RED!
    expected_band0[0..4].copy_from_slice(&WHITE);
    expected_band0[2 * 4..3 * 4].copy_from_slice(&BLUE);

    let mut polluted_band0 = expected_band0.clone();
    // What band 0 would look like if the failed GREEN 2x2 patch had not been rolled back:
    polluted_band0[4..8].copy_from_slice(&GREEN); // (1, 0)
    polluted_band0[row_bytes..row_bytes + 4].copy_from_slice(&GREEN); // (0, 1)
    polluted_band0[row_bytes + 4..row_bytes + 8].copy_from_slice(&GREEN); // (1, 1)

    let expected_hash = aqueduct::cas::hash(&expected_band0);
    let polluted_hash = aqueduct::cas::hash(&polluted_band0);
    assert_ne!(
        f3_slot_sets[0].hash, polluted_hash,
        "w.rgba_cache was polluted with failed GREEN patch at (1,0)/(0,1)/(1,1)!"
    );
    assert_eq!(
        f3_slot_sets[0].hash, expected_hash,
        "band 0 CAS hash after v2 rebind must match pixel-exact rolled-back surface ((0,0)=WHITE, (2,0)=BLUE, rest=RED)"
    );

    drop(bridge);
    let _ = server_thread.join();
}

// ---------------------------------------------------------------------------
// 13. M6 Phase 1 Regression Tests: v1 -> v2 NodeClear(1) Surface Cleanup
// ---------------------------------------------------------------------------

fn wait_for_sync_barrier(
    bridge: &mut FrescoBridge,
    rx: &mpsc::Receiver<RecordedWire>,
    out: &mut Vec<u8>,
) -> Vec<RecordedWire> {
    bridge
        .push_initial_appearance(out)
        .expect("sync barrier OP_APPEARANCE");
    out.clear();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut collected = Vec::new();
    let mut saw_appearance = false;
    while Instant::now() < deadline && !saw_appearance {
        for item in drain_recorded(rx) {
            if item.op == control::OP_APPEARANCE {
                saw_appearance = true;
            }
            collected.push(item);
        }
        if !saw_appearance {
            thread::sleep(Duration::from_millis(5));
        }
    }
    assert!(saw_appearance, "expected OP_APPEARANCE barrier from mock frescod");
    collected
}

fn cleared_node_ids(ops: &[RecordedWire]) -> Vec<u32> {
    ops.iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_CLEAR)
        .map(|m| {
            decode::<SceneNodeClearPayload>(&m.payload)
                .expect("decode SceneNodeClearPayload")
                .node_id
        })
        .collect()
}

fn texture_node_ids(ops: &[RecordedWire]) -> Vec<u32> {
    ops.iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .map(|m| decode::<SceneNodeSetPayload>(&m.payload).expect("decode SceneNodeSetPayload"))
        .filter(|ns| ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE)
        .map(|ns| ns.node_id)
        .collect()
}

#[test]
fn v1_to_v2_node_clear_single_band_hybrid_and_fallback_roundtrip() {
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let mem = SliceGuestMemory::default();
    let now = Instant::now();
    let mut out = Vec::new();

    // Frame 1 (v1): Blob + SlotSetBlob(slot 1, 32x32) + NodeSetSurface(node_id: 1, slot 1).
    let rgba = vec![0x44u8; 32 * 32 * 4];
    let sha: [u8; 32] = Sha256::digest(&rgba).into();
    bridge
        .handle_guest_message(GuestMessage::Blob(rgba), &mem, Some(&mut out), now)
        .expect("Blob");
    bridge
        .handle_guest_message(GuestMessage::Begin(frame_begin(1, 1, 0)), &mem, Some(&mut out), now)
        .expect("Begin v1");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotSetBlob {
                slot_id: 1,
                width: 32,
                height: 32,
                format: PixelFormat::Rgba8,
                sha256: sha,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotSetBlob v1");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetSurface {
                node_id: 1,
                slot_id: 1,
                z: 0,
                x: 0,
                y: 0,
                width: 32,
                height: 32,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetSurface v1");
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .expect("End v1");
    out.clear();

    let f1_ops = wait_for_frame_ops(&rx);
    let f1_tex_nodes = texture_node_ids(&f1_ops);
    assert_eq!(f1_tex_nodes.len(), 1);
    let v1_fnode = f1_tex_nodes[0];
    let budget_before = bridge.texture_used_bytes();
    assert!(budget_before > 0);

    // Frame 2 (v2 hybrid, reusing slot 1 with NO re-upload):
    // NodeClear(1) + NodeSetGroup(16) + NodeSetRectRounded(4112) + NodeSetTextureXf(4113, slot 1).
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 2, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin v2");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeClear { node_id: 1 }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeClear(1)");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetGroup {
                node_id: 16,
                parent: None,
                order: 0,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                clip: None,
                opacity: 1.0,
                flags: 0,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetGroup(16)");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetRectRounded {
                node_id: 4112,
                z: 0,
                x: 0.0,
                y: 0.0,
                w: 100.0,
                h: 40.0,
                radius: 6.0,
                rgba: [242, 244, 246, 255],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetRectRounded(4112)");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetTextureXf {
                node_id: 4113,
                slot_id: 1,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                w: 32.0,
                h: 32.0,
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                opacity: 1.0,
                clip: None,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetTextureXf reusing slot 1");
    bridge
        .handle_guest_message(GuestMessage::End { version: 2 }, &mem, Some(&mut out), now)
        .expect("End v2");
    out.clear();

    let f2_ops = wait_for_frame_ops(&rx);
    let begin_idx = f2_ops
        .iter()
        .position(|m| m.op == control::OP_SCENE_FRAME_BEGIN)
        .expect("OP_SCENE_FRAME_BEGIN");
    let end_idx = f2_ops
        .iter()
        .position(|m| m.op == control::OP_SCENE_FRAME_END)
        .expect("OP_SCENE_FRAME_END");
    let clear_idx = f2_ops
        .iter()
        .position(|m| m.op == control::OP_SCENE_NODE_CLEAR)
        .expect("OP_SCENE_NODE_CLEAR");
    assert_eq!(
        f2_ops
            .iter()
            .filter(|m| m.op == control::OP_SCENE_FRAME_BEGIN)
            .count(),
        1
    );
    assert_eq!(
        f2_ops
            .iter()
            .filter(|m| m.op == control::OP_SCENE_FRAME_END)
            .count(),
        1
    );
    assert!(begin_idx < clear_idx && clear_idx < end_idx);
    assert_eq!(cleared_node_ids(&f2_ops), vec![v1_fnode]);
    assert!(
        !f2_ops.iter().any(|m| m.op == control::OP_SLOT_CLEAR),
        "NodeClear must preserve texture slots"
    );
    assert_eq!(bridge.texture_used_bytes(), budget_before);
    assert_eq!(
        f2_ops
            .iter()
            .filter(|m| m.op == control::OP_WINDOW_PRESENT)
            .count(),
        1
    );
    assert_eq!(
        f2_ops
            .iter()
            .filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE)
            .count(),
        0
    );

    let root_group_fnode = f2_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .map(|m| decode::<SceneNodeSetPayload>(&m.payload).expect("SceneNodeSetPayload"))
        .find(|ns| ns.op_id == scene_ops::ATRIUM_CORE_GROUP)
        .expect("root group set")
        .node_id;

    // Frame 3 (idempotent duplicate NodeClear(1) + unknown NodeClear(999)):
    // zero OP_SCENE_NODE_CLEAR and zero OP_SCENE_FRAME_BEGIN..END.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 3, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin noop");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeClear { node_id: 1 }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("duplicate NodeClear(1)");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeClear { node_id: 999 }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("unknown NodeClear(999)");
    bridge
        .handle_guest_message(GuestMessage::End { version: 3 }, &mem, Some(&mut out), now)
        .expect("End noop");
    out.clear();

    let f3_ops = wait_for_sync_barrier(&mut bridge, &rx, &mut out);
    assert!(cleared_node_ids(&f3_ops).is_empty());
    assert!(!f3_ops.iter().any(|m| m.op == control::OP_SCENE_FRAME_BEGIN));
    assert!(!f3_ops.iter().any(|m| m.op == control::OP_SCENE_FRAME_END));

    // Frame 4 (v2 -> v1 fallback via sub-rect SlotUpdateRegion + NodeSetSurface):
    // must re-install ATRIUM_CORE_TEXTURE on v1_fnode and emit full OP_WINDOW_PRESENT.
    bridge
        .handle_guest_message(GuestMessage::Begin(frame_begin(1, 4, 0)), &mem, Some(&mut out), now)
        .expect("Begin v1 fallback");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotUpdateRegion {
                slot_id: 1,
                x: 4,
                y: 4,
                width: 8,
                height: 8,
                format: PixelFormat::Rgba8,
                pixels: vec![0x99u8; 8 * 8 * 4],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotUpdateRegion fallback");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetSurface {
                node_id: 1,
                slot_id: 1,
                z: 0,
                x: 0,
                y: 0,
                width: 32,
                height: 32,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetSurface fallback");
    bridge
        .handle_guest_message(GuestMessage::End { version: 4 }, &mem, Some(&mut out), now)
        .expect("End v1 fallback");
    out.clear();

    let f4_ops = wait_for_frame_ops(&rx);
    assert_eq!(texture_node_ids(&f4_ops), vec![v1_fnode]);
    assert_eq!(
        f4_ops
            .iter()
            .filter(|m| m.op == control::OP_WINDOW_PRESENT)
            .count(),
        1
    );
    assert_eq!(
        f4_ops
            .iter()
            .filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE)
            .count(),
        0
    );

    // Frame 5 (v1 -> v2 second recovery): NodeClear(1) + NodeClear(16) + NodeSetGroup(16)
    // must clear BOTH v1_fnode and root_group_fnode inside one frame bracket.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 5, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin v2 recovery");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeClear { node_id: 1 }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeClear(1) recovery");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeClear { node_id: 16 }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeClear(16) recovery");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetGroup {
                node_id: 16,
                parent: None,
                order: 0,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                clip: None,
                opacity: 1.0,
                flags: 0,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetGroup(16) recovery");
    bridge
        .handle_guest_message(GuestMessage::End { version: 5 }, &mem, Some(&mut out), now)
        .expect("End v2 recovery");
    out.clear();

    let f5_ops = wait_for_frame_ops(&rx);
    assert_eq!(
        f5_ops
            .iter()
            .filter(|m| m.op == control::OP_SCENE_FRAME_BEGIN)
            .count(),
        1
    );
    assert_eq!(
        f5_ops
            .iter()
            .filter(|m| m.op == control::OP_SCENE_FRAME_END)
            .count(),
        1
    );
    assert_eq!(cleared_node_ids(&f5_ops), vec![v1_fnode, root_group_fnode]);

    // Frame 6a (back to v1) then Frame 6b (v2 hybrid where SlotSetBlob precedes NodeClear(1)):
    // v1_fnode must be cleared EXACTLY ONCE (no duplicate clear when SlotSetBlob already retired it).
    bridge
        .handle_guest_message(GuestMessage::Begin(frame_begin(1, 6, 0)), &mem, Some(&mut out), now)
        .expect("Begin v1 before hybrid dedup");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetSurface {
                node_id: 1,
                slot_id: 1,
                z: 0,
                x: 0,
                y: 0,
                width: 32,
                height: 32,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetSurface re-install");
    bridge
        .handle_guest_message(GuestMessage::End { version: 6 }, &mem, Some(&mut out), now)
        .expect("End v1 before hybrid dedup");
    let _ = wait_for_frame_ops(&rx);
    out.clear();

    let rgba2 = vec![0x55u8; 32 * 32 * 4];
    let sha2: [u8; 32] = Sha256::digest(&rgba2).into();
    bridge
        .handle_guest_message(GuestMessage::Blob(rgba2), &mem, Some(&mut out), now)
        .expect("Blob 2");
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 7, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin v2 hybrid dedup");
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotSetBlob {
                slot_id: 1,
                width: 32,
                height: 32,
                format: PixelFormat::Rgba8,
                sha256: sha2,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("SlotSetBlob v2");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeClear { node_id: 1 }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeClear(1) after v2 SlotSetBlob");
    bridge
        .handle_guest_message(GuestMessage::End { version: 7 }, &mem, Some(&mut out), now)
        .expect("End v2 hybrid dedup");

    let f7_ops = wait_for_frame_ops(&rx);
    assert_eq!(
        cleared_node_ids(&f7_ops),
        vec![v1_fnode],
        "v1 auto-node must be cleared exactly once when v2 SlotSetBlob precedes NodeClear(1)"
    );

    drop(bridge);
    let _ = server_thread.join();
}

#[test]
fn v1_to_v2_node_clear_multiband_tiled_and_fallback_roundtrip() {
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let now = Instant::now();
    let mut out = Vec::new();

    // 2560 x 2048 = 20 MiB > MAX_BAND_BYTES -> 2 horizontal bands.
    let width = 2560u32;
    let height = 2048u32;
    let mem = SliceGuestMemory {
        bytes: vec![0x33u8; (width as usize) * (height as usize) * 4],
    };

    // Frame 1 (v1): multi-band ShmSurface + NodeSetSurface(node_id: 1, slot_id: 1).
    bridge
        .handle_guest_message(GuestMessage::Begin(frame_begin(1, 1, 0)), &mem, Some(&mut out), now)
        .expect("Begin v1 multiband");
    bridge
        .handle_guest_message(
            GuestMessage::ShmSurface(peregrinus_wire::ShmSurfaceDesc {
                slot_id: 1,
                width,
                height,
                stride: width * 4,
                format: PixelFormat::Rgba8,
                dmg_x: 0,
                dmg_y: 0,
                dmg_w: width,
                dmg_h: height,
                segments: vec![peregrinus_wire::GuestSgSeg {
                    gpa: 0,
                    len: width * height * 4,
                }],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("ShmSurface v1 multiband");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetSurface {
                node_id: 1,
                slot_id: 1,
                z: 0,
                x: 0,
                y: 0,
                width,
                height,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetSurface v1 multiband");
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .expect("End v1 multiband");
    out.clear();

    let f1_ops = wait_for_frame_ops(&rx);
    let band_fnodes = texture_node_ids(&f1_ops);
    assert_eq!(band_fnodes.len(), 2, "expected 2 tiled bands");
    let budget_before = bridge.texture_used_bytes();

    // Frame 2 (v2 pure vector, zero slot upload): NodeClear(1) + NodeSetGroup(16) + RectRounded.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 2, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin v2 pure vector");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeClear { node_id: 1 }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeClear(1) multiband");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetGroup {
                node_id: 16,
                parent: None,
                order: 0,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                clip: None,
                opacity: 1.0,
                flags: 0,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetGroup(16)");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetRectRounded {
                node_id: 4112,
                z: 0,
                x: 0.0,
                y: 0.0,
                w: 200.0,
                h: 60.0,
                radius: 8.0,
                rgba: [250, 251, 252, 255],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetRectRounded");
    bridge
        .handle_guest_message(GuestMessage::End { version: 2 }, &mem, Some(&mut out), now)
        .expect("End v2 pure vector");
    out.clear();

    let f2_ops = wait_for_frame_ops(&rx);
    assert_eq!(
        f2_ops
            .iter()
            .filter(|m| m.op == control::OP_SCENE_FRAME_BEGIN)
            .count(),
        1
    );
    assert_eq!(
        f2_ops
            .iter()
            .filter(|m| m.op == control::OP_SCENE_FRAME_END)
            .count(),
        1
    );
    assert_eq!(cleared_node_ids(&f2_ops), band_fnodes);
    assert!(!f2_ops.iter().any(|m| m.op == control::OP_SLOT_CLEAR));
    assert_eq!(bridge.texture_used_bytes(), budget_before);

    let root_group_fnode = f2_ops
        .iter()
        .filter(|m| m.op == control::OP_SCENE_NODE_SET)
        .map(|m| decode::<SceneNodeSetPayload>(&m.payload).expect("SceneNodeSetPayload"))
        .find(|ns| ns.op_id == scene_ops::ATRIUM_CORE_GROUP)
        .expect("root group")
        .node_id;

    // Frame 3 (v2 -> v1 fallback via NodeSetSurface without re-upload):
    // both tiled bands must re-install ATRIUM_CORE_TEXTURE and emit full OP_WINDOW_PRESENT.
    bridge
        .handle_guest_message(GuestMessage::Begin(frame_begin(1, 3, 0)), &mem, Some(&mut out), now)
        .expect("Begin v1 fallback multiband");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetSurface {
                node_id: 1,
                slot_id: 1,
                z: 0,
                x: 0,
                y: 0,
                width,
                height,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetSurface multiband fallback");
    bridge
        .handle_guest_message(GuestMessage::End { version: 3 }, &mem, Some(&mut out), now)
        .expect("End v1 fallback multiband");
    out.clear();

    let f3_ops = wait_for_frame_ops(&rx);
    assert_eq!(texture_node_ids(&f3_ops), band_fnodes);
    assert_eq!(
        f3_ops
            .iter()
            .filter(|m| m.op == control::OP_WINDOW_PRESENT)
            .count(),
        1
    );

    // Frame 4 (v1 -> v2 recovery): clears both bands AND root_group_fnode in one bracket.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 4, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin v2 recovery multiband");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeClear { node_id: 1 }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeClear(1) multiband recovery");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeClear { node_id: 16 }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeClear(16) multiband recovery");
    bridge
        .handle_guest_message(GuestMessage::End { version: 4 }, &mem, Some(&mut out), now)
        .expect("End v2 recovery multiband");

    let f4_ops = wait_for_frame_ops(&rx);
    assert_eq!(
        f4_ops
            .iter()
            .filter(|m| m.op == control::OP_SCENE_FRAME_BEGIN)
            .count(),
        1
    );
    assert_eq!(
        f4_ops
            .iter()
            .filter(|m| m.op == control::OP_SCENE_FRAME_END)
            .count(),
        1
    );
    let mut expected_clears = band_fnodes;
    expected_clears.push(root_group_fnode);
    assert_eq!(cleared_node_ids(&f4_ops), expected_clears);

    drop(bridge);
    let _ = server_thread.join();
}

#[test]
fn v1_to_v2_node_clear_shm_ring_and_fallback_roundtrip() {
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    bridge.set_shm_slots(true, 2);
    let now = Instant::now();
    let mut out = Vec::new();
    let width = 32u32;
    let height = 32u32;
    let mem = SliceGuestMemory {
        bytes: vec![0x66u8; (width as usize) * (height as usize) * 4],
    };

    // Frame 1 (v1 SHM ring): ShmSurface(slot 1) + NodeSetSurface(node_id: 1, slot 1).
    bridge
        .handle_guest_message(GuestMessage::Begin(frame_begin(1, 1, 0)), &mem, Some(&mut out), now)
        .expect("Begin v1 shm");
    bridge
        .handle_guest_message(
            GuestMessage::ShmSurface(peregrinus_wire::ShmSurfaceDesc {
                slot_id: 1,
                width,
                height,
                stride: width * 4,
                format: PixelFormat::Rgba8,
                dmg_x: 0,
                dmg_y: 0,
                dmg_w: width,
                dmg_h: height,
                segments: vec![peregrinus_wire::GuestSgSeg {
                    gpa: 0,
                    len: width * height * 4,
                }],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("ShmSurface v1");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetSurface {
                node_id: 1,
                slot_id: 1,
                z: 0,
                x: 0,
                y: 0,
                width,
                height,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetSurface v1 shm");
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .expect("End v1 shm");
    out.clear();

    let f1_ops = wait_for_frame_ops(&rx);
    let shm_fnodes = texture_node_ids(&f1_ops);
    assert_eq!(shm_fnodes.len(), 1);
    let shm_fnode = shm_fnodes[0];
    let ring_bytes = bridge.shm_ring_bytes(1, 1).expect("shm ring bytes");
    assert!(ring_bytes > 0);

    // Frame 2 (v2): NodeClear(1) + NodeSetTextureXf(4112, slot 1) reusing SHM ring.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 2, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Begin v2 shm");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeClear { node_id: 1 }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeClear(1) shm");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetTextureXf {
                node_id: 4112,
                slot_id: 1,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                w: width as f32,
                h: height as f32,
                uv_rect: [0.0, 0.0, 1.0, 1.0],
                opacity: 1.0,
                clip: None,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetTextureXf reusing SHM slot 1");
    bridge
        .handle_guest_message(GuestMessage::End { version: 2 }, &mem, Some(&mut out), now)
        .expect("End v2 shm");
    out.clear();

    let f2_ops = wait_for_frame_ops(&rx);
    assert_eq!(
        f2_ops
            .iter()
            .filter(|m| m.op == control::OP_SCENE_FRAME_BEGIN)
            .count(),
        1
    );
    assert_eq!(
        f2_ops
            .iter()
            .filter(|m| m.op == control::OP_SCENE_FRAME_END)
            .count(),
        1
    );
    assert_eq!(cleared_node_ids(&f2_ops), vec![shm_fnode]);
    assert!(!f2_ops.iter().any(|m| m.op == control::OP_SLOT_CLEAR));
    assert_eq!(bridge.shm_ring_bytes(1, 1), Some(ring_bytes));
    assert!(f2_ops.iter().any(|m| {
        m.op == control::OP_SCENE_NODE_SET
            && decode::<SceneNodeSetPayload>(&m.payload)
                .map(|ns| ns.op_id == scene_ops::ATRIUM_CORE_TEXTURE_XF)
                .unwrap_or(false)
    }));

    // Frame 3 (v2 -> v1 fallback via sub-rect ShmSurface + NodeSetSurface):
    // must re-install ATRIUM_CORE_TEXTURE on shm_fnode and emit full OP_WINDOW_PRESENT.
    bridge
        .handle_guest_message(GuestMessage::Begin(frame_begin(1, 3, 0)), &mem, Some(&mut out), now)
        .expect("Begin v1 shm fallback");
    bridge
        .handle_guest_message(
            GuestMessage::ShmSurface(peregrinus_wire::ShmSurfaceDesc {
                slot_id: 1,
                width,
                height,
                stride: width * 4,
                format: PixelFormat::Rgba8,
                dmg_x: 0,
                dmg_y: 0,
                dmg_w: 8,
                dmg_h: 8,
                segments: vec![peregrinus_wire::GuestSgSeg {
                    gpa: 0,
                    len: width * height * 4,
                }],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("ShmSurface subrect fallback");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetSurface {
                node_id: 1,
                slot_id: 1,
                z: 0,
                x: 0,
                y: 0,
                width,
                height,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("NodeSetSurface shm fallback");
    bridge
        .handle_guest_message(GuestMessage::End { version: 3 }, &mem, Some(&mut out), now)
        .expect("End v1 shm fallback");

    let f3_ops = wait_for_frame_ops(&rx);
    assert_eq!(texture_node_ids(&f3_ops), vec![shm_fnode]);
    assert_eq!(
        f3_ops
            .iter()
            .filter(|m| m.op == control::OP_WINDOW_PRESENT)
            .count(),
        1
    );
    assert_eq!(
        f3_ops
            .iter()
            .filter(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE)
            .count(),
        0
    );

    drop(bridge);
    let _ = server_thread.join();
}

fn wait_until_unread_record_queued(guest: &UnixStream, expected_tag: u8) {
    use std::os::fd::AsRawFd;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut peek = [0u8; 5];
    loop {
        let now = Instant::now();
        assert!(
            now < deadline,
            "timed out waiting for unread host->guest record tag {expected_tag:#x}"
        );
        let remain_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .min(50) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd: guest.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` is a valid stack-allocated `libc::pollfd` of length 1.
        let rc = unsafe { libc::poll(&mut pfd, 1, remain_ms) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            panic!("poll guest socket: {err}");
        }
        if rc == 0 {
            continue;
        }
        // SAFETY: `peek` is a valid 5-byte writable buffer; `MSG_PEEK | MSG_DONTWAIT`
        // verifies queued bytes without removing them from `guest`'s kernel recv queue.
        let n = unsafe {
            libc::recv(
                guest.as_raw_fd(),
                peek.as_mut_ptr().cast::<libc::c_void>(),
                peek.len(),
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if matches!(
                err.kind(),
                std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
            ) {
                continue;
            }
            panic!("recv(MSG_PEEK) on guest socket: {err}");
        }
        if (n as usize) >= peek.len() {
            assert_eq!(
                peek[4], expected_tag,
                "expected queued host->guest tag {expected_tag:#x}, got {:#x}",
                peek[4]
            );
            return;
        }
    }
}

#[test]
fn serve_fen1_stream_v2_handles_record_boundary_connreset_and_rejects_truncation() {
    // Positive case 1: WindowHeader -> wait for unread TAG_APPEARANCE -> drop guest -> Ok(0).
    {
        let (mut bridge, _rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
        let (mut guest, mut bridge_sock) = UnixStream::pair().unwrap();
        bridge_sock
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        bridge_sock
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut bridge_writer = bridge_sock.try_clone().unwrap();

        let srv = thread::spawn(move || {
            let mem = SliceGuestMemory::default();
            let res = bridge.serve_fen1_stream_v2(&mut bridge_sock, &mut bridge_writer, &mem);
            drop(bridge);
            res
        });

        WindowHeader {
            window: 1,
            epoch: 1,
        }
        .write_to(&mut guest)
        .unwrap();
        guest.flush().unwrap();
        wait_until_unread_record_queued(&guest, tag::APPEARANCE);
        drop(guest);

        assert_eq!(srv.join().unwrap().unwrap(), 0);
        let _ = server_thread.join();
    }

    // Positive case 2: WindowHeader + Begin + End without reading TAG_APPEARANCE or Ack -> Ok(2).
    {
        let (mut bridge, _rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
        let (mut guest, mut bridge_sock) = UnixStream::pair().unwrap();
        bridge_sock
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        bridge_sock
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut bridge_writer = bridge_sock.try_clone().unwrap();

        let srv = thread::spawn(move || {
            let mem = SliceGuestMemory::default();
            let res = bridge.serve_fen1_stream_v2(&mut bridge_sock, &mut bridge_writer, &mem);
            drop(bridge);
            res
        });

        WindowHeader {
            window: 1,
            epoch: 1,
        }
        .write_to(&mut guest)
        .unwrap();
        guest.flush().unwrap();
        wait_until_unread_record_queued(&guest, tag::APPEARANCE);

        GuestMessage::Begin(frame_begin(1, 1, FEATURE_SCENE_V2))
            .write_to(&mut guest)
            .unwrap();
        GuestMessage::End { version: 1 }
            .write_to(&mut guest)
            .unwrap();
        guest.flush().unwrap();
        drop(guest);

        assert_eq!(srv.join().unwrap().unwrap(), 2);
        let _ = server_thread.join();
    }

    // Negative case 1: Truncated 2-byte record prefix with unread TAG_APPEARANCE -> Err.
    {
        let (mut bridge, _rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
        let (mut guest, mut bridge_sock) = UnixStream::pair().unwrap();
        bridge_sock
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        bridge_sock
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut bridge_writer = bridge_sock.try_clone().unwrap();

        let srv = thread::spawn(move || {
            let mem = SliceGuestMemory::default();
            let res = bridge.serve_fen1_stream_v2(&mut bridge_sock, &mut bridge_writer, &mem);
            drop(bridge);
            res
        });

        WindowHeader {
            window: 1,
            epoch: 1,
        }
        .write_to(&mut guest)
        .unwrap();
        guest.flush().unwrap();
        wait_until_unread_record_queued(&guest, tag::APPEARANCE);
        guest.write_all(&[0x05u8, 0x00]).unwrap();
        guest.flush().unwrap();
        drop(guest);

        let err = srv
            .join()
            .unwrap()
            .expect_err("truncated 2-byte prefix must fail closed");
        assert!(
            matches!(err, BridgeError::Wire(WireError::Io(_))),
            "expected Wire(Io), got {err:?}"
        );
        let _ = server_thread.join();
    }

    // Negative case 2: Valid 4-byte length + truncated body with unread TAG_APPEARANCE -> Err.
    {
        let (mut bridge, _rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
        let (mut guest, mut bridge_sock) = UnixStream::pair().unwrap();
        bridge_sock
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        bridge_sock
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut bridge_writer = bridge_sock.try_clone().unwrap();

        let srv = thread::spawn(move || {
            let mem = SliceGuestMemory::default();
            let res = bridge.serve_fen1_stream_v2(&mut bridge_sock, &mut bridge_writer, &mem);
            drop(bridge);
            res
        });

        WindowHeader {
            window: 1,
            epoch: 1,
        }
        .write_to(&mut guest)
        .unwrap();
        guest.flush().unwrap();
        wait_until_unread_record_queued(&guest, tag::APPEARANCE);
        let mut truncated = Vec::new();
        truncated.extend_from_slice(&5u32.to_le_bytes());
        truncated.extend_from_slice(&[tag::WINDOW_CLOSE, 0x01]);
        guest.write_all(&truncated).unwrap();
        guest.flush().unwrap();
        drop(guest);

        let err = srv
            .join()
            .unwrap()
            .expect_err("truncated record body must fail closed");
        assert!(
            matches!(err, BridgeError::Wire(WireError::Io(_))),
            "expected Wire(Io), got {err:?}"
        );
        let _ = server_thread.join();
    }
}

// ---------------------------------------------------------------------------
// 15. M6 Phase 2 Tier-5 Adversarial Regression Tests (A-B1, A-B2, A-B3, A-B4)
// ---------------------------------------------------------------------------

#[test]
fn t5_a_b1_mid_frame_popup_dismissed_deferred_until_end_in_serve_fen1_stream_v2() {
    let (mut bridge, rx, ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let (mut guest, mut bridge_sock) = UnixStream::pair().unwrap();
    guest
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    bridge_sock
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    bridge_sock
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut bridge_writer = bridge_sock.try_clone().unwrap();

    let srv = thread::spawn(move || {
        let mem = SliceGuestMemory::default();
        let res = bridge.serve_fen1_stream_v2(&mut bridge_sock, &mut bridge_writer, &mem);
        drop(bridge);
        res
    });

    // 1. Handshake + initial Appearance.
    WindowHeader {
        window: 1,
        epoch: 1,
    }
    .write_to(&mut guest)
    .unwrap();
    guest.flush().unwrap();
    assert!(matches!(
        HostMessage::read_from(&mut guest).unwrap(),
        Some(HostMessage::Appearance(_))
    ));

    // 2. Create parent window 1 via frame 1, then open popup 100.
    GuestMessage::Begin(frame_begin(1, 1, FEATURE_SCENE_V2))
        .write_to(&mut guest)
        .unwrap();
    GuestMessage::End { version: 1 }
        .write_to(&mut guest)
        .unwrap();
    guest.flush().unwrap();
    assert!(matches!(
        HostMessage::read_from(&mut guest).unwrap(),
        Some(HostMessage::Ack(Ack::Holds {
            window: 1,
            version: 1,
            ..
        }))
    ));

    GuestMessage::PopupOpen(PopupOpen {
        popup_id: 100,
        parent_window: 1,
        anchor: [10.0, 20.0, 40.0, 24.0],
        side: popup_side::BELOW,
        align: popup_align::START,
        width: 160,
        height: 120,
        grab: true,
    })
    .write_to(&mut guest)
    .unwrap();
    guest.flush().unwrap();

    // Wait for mock frescod to see OP_POPUP_CREATE (popup fresco_id = 11; parent = 10).
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_popup_create = false;
    while Instant::now() < deadline && !saw_popup_create {
        for item in drain_recorded(&rx) {
            if item.op == control::OP_POPUP_CREATE {
                saw_popup_create = true;
            }
        }
        if !saw_popup_create {
            thread::sleep(Duration::from_millis(5));
        }
    }
    assert!(saw_popup_create, "expected OP_POPUP_CREATE");

    // 3. Begin popup frame, send first Op, and send a mid-frame FontOpen RPC (which uncorks
    //    OP_SCENE_FRAME_BEGIN + OP_SCENE_NODE_SET to mock frescod while active_frame_window
    //    stays Some(100), i.e., bridge.has_active_frame() == true).
    GuestMessage::Begin(frame_begin(100, 1, FEATURE_SCENE_V2))
        .write_to(&mut guest)
        .unwrap();
    make_op(SceneOp::NodeSetRectRounded {
        node_id: 1,
        z: 0,
        x: 0.0,
        y: 0.0,
        w: 160.0,
        h: 120.0,
        radius: 8.0,
        rgba: [255, 255, 255, 255],
    })
    .write_to(&mut guest)
    .unwrap();
    GuestMessage::FontOpen(FontOpen {
        req_id: 1,
        name: "Inter".to_owned(),
    })
    .write_to(&mut guest)
    .unwrap();
    guest.flush().unwrap();

    // Deterministic mid-frame sync barrier: observing OP_SCENE_NODE_SET and FontReply proves
    // the server thread has processed Begin(100) + Op(1) + FontOpen and has
    // bridge.has_active_frame() == true.
    assert!(matches!(
        HostMessage::read_from(&mut guest).unwrap(),
        Some(HostMessage::FontReply(r)) if r.req_id == 1 && r.font_id != 0
    ));
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_first_node_set = false;
    while Instant::now() < deadline && !saw_first_node_set {
        for item in drain_recorded(&rx) {
            if item.op == control::OP_SCENE_NODE_SET {
                saw_first_node_set = true;
            }
        }
        if !saw_first_node_set {
            thread::sleep(Duration::from_millis(5));
        }
    }
    assert!(
        saw_first_node_set,
        "expected first OP_SCENE_NODE_SET while popup frame is active"
    );

    // Queue PopupDismissed asynchronously ONLY after confirming bridge.has_active_frame() == true.
    let dismissed_payload = encode(&PopupDismissedEvent {
        window_id: 11,
        reason: popup_dismiss::PRESS_OUTSIDE,
    })
    .unwrap();
    ev_tx
        .send(vec![(control::EV_POPUP_DISMISSED, dismissed_payload)])
        .unwrap();
    // Give mock frescod time (read_timeout = 20 ms) to push EV_POPUP_DISMISSED onto the
    // Aqueduct socket before the guest sends the second Op and End.
    thread::sleep(Duration::from_millis(50));

    make_op(SceneOp::NodeSetRectRounded {
        node_id: 2,
        z: 1,
        x: 4.0,
        y: 4.0,
        w: 152.0,
        h: 28.0,
        radius: 4.0,
        rgba: [240, 240, 240, 255],
    })
    .write_to(&mut guest)
    .unwrap();
    GuestMessage::End { version: 1 }
        .write_to(&mut guest)
        .unwrap();
    guest.flush().unwrap();

    // Must receive Ack for the completed popup frame FIRST, then PopupEvent::Dismissed!
    let msg1 = HostMessage::read_from(&mut guest)
        .unwrap()
        .expect("expected Ack after End");
    assert!(
        matches!(
            msg1,
            HostMessage::Ack(Ack::Holds {
                window: 100,
                version: 1,
                ..
            })
        ),
        "expected Ack(window=100, v=1) before PopupDismissed, got {msg1:?}"
    );
    let msg2 = HostMessage::read_from(&mut guest)
        .unwrap()
        .expect("expected PopupEvent::Dismissed after End");
    assert!(
        matches!(
            msg2,
            HostMessage::PopupEvent(PopupEvent::Dismissed {
                popup_id: 100,
                reason: popup_dismiss::PRESS_OUTSIDE,
            })
        ),
        "expected PopupEvent::Dismissed(100), got {msg2:?}"
    );

    // Confirm the second Op also reached mock frescod on the live popup frame.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_second_node_set = false;
    while Instant::now() < deadline && !saw_second_node_set {
        for item in drain_recorded(&rx) {
            if item.op == control::OP_SCENE_NODE_SET {
                saw_second_node_set = true;
            }
        }
        if !saw_second_node_set {
            thread::sleep(Duration::from_millis(5));
        }
    }
    assert!(
        saw_second_node_set,
        "expected second OP_SCENE_NODE_SET on live popup frame before dismissal"
    );

    drop(guest);
    let served = srv
        .join()
        .unwrap()
        .expect("serve_fen1_stream_v2 must succeed despite mid-frame PopupDismissed");
    assert_eq!(served, 8);
    let _ = server_thread.join();
}

#[test]
fn t5_a_b2_pre_frame_popup_dismissed_drains_inflight_and_allows_reuse() {
    use peregrinus_wire::{GuestSgSeg, ShmSurfaceDesc};

    let (mut bridge, rx, ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let mem = SliceGuestMemory::default();
    let now = Instant::now();
    let mut out = Vec::new();

    // 1. Create parent window 1 (fresco_id = 10) and popup 100 (fresco_id = 11).
    bridge.ensure_window(1, 640, 480).unwrap();
    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 100,
                parent_window: 1,
                anchor: [10.0, 20.0, 40.0, 24.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 160,
                height: 120,
                grab: true,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    assert_eq!(bridge.popup_count(), 1);
    let _ = wait_for_sync_barrier(&mut bridge, &rx, &mut out);

    // 2. Dismiss popup 100 asynchronously from frescod.
    let dismissed_100 = encode(&PopupDismissedEvent {
        window_id: 11,
        reason: popup_dismiss::PRESS_OUTSIDE,
    })
    .unwrap();
    ev_tx
        .send(vec![(control::EV_POPUP_DISMISSED, dismissed_100)])
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && bridge.popup_count() > 0 {
        bridge.poll_fresco_events(&mut out, now).unwrap();
        if bridge.popup_count() > 0 {
            thread::sleep(Duration::from_millis(5));
        }
    }
    assert_eq!(bridge.popup_count(), 0);
    out.clear();
    let _ = wait_for_sync_barrier(&mut bridge, &rx, &mut out);

    // 3. In-flight BEGIN(100) .. BLOB .. OP .. SHM_SURFACE .. END must NOT spawn a zombie
    //    top-level window, must NOT reserve texture budget, and MUST return Ack::Holds.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(100, 7, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("in-flight Begin(100) after PopupDismissed must enter discarded_frame");
    assert!(
        bridge.has_active_frame(),
        "discarded_frame must count as active frame for frame-boundary polling"
    );

    // Nested Begin during discarded_frame must still fail closed (and reset discarded_frame).
    let nested_err = bridge.handle_guest_message(
        GuestMessage::Begin(frame_begin(100, 8, FEATURE_SCENE_V2)),
        &mem,
        Some(&mut out),
        now,
    );
    assert!(
        nested_err.is_err(),
        "nested Begin inside discarded_frame must fail closed"
    );
    assert!(!bridge.has_active_frame());

    // Re-enter discarded_frame for 100 and drain Blob, valid Op, valid ShmSurface, and End.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(100, 9, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    bridge
        .handle_guest_message(
            GuestMessage::Blob(vec![0xAA; 16]),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetRectRounded {
                node_id: 1,
                z: 0,
                x: 0.0,
                y: 0.0,
                w: 100.0,
                h: 80.0,
                radius: 6.0,
                rgba: [242, 244, 246, 255],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    bridge
        .handle_guest_message(
            GuestMessage::ShmSurface(ShmSurfaceDesc {
                slot_id: 1,
                width: 2,
                height: 2,
                stride: 8,
                format: PixelFormat::Rgba8,
                dmg_x: 0,
                dmg_y: 0,
                dmg_w: 2,
                dmg_h: 2,
                segments: vec![GuestSgSeg { gpa: 0, len: 16 }],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    bridge
        .handle_guest_message(GuestMessage::End { version: 9 }, &mem, Some(&mut out), now)
        .unwrap();
    assert!(!bridge.has_active_frame());
    assert_eq!(bridge.texture_used_bytes(), 0);
    assert!(
        bridge.fresco_window_id(100).is_none(),
        "dismissed popup 100 must NOT be recreated as a top-level window"
    );
    let mut cur = std::io::Cursor::new(&out);
    assert_eq!(
        HostMessage::read_from(&mut cur).unwrap(),
        Some(HostMessage::Ack(Ack::Holds {
            window: 100,
            epoch: 1,
            version: 9,
        }))
    );
    out.clear();

    // Hostile wire ops and mismatched End version inside discarded_frame MUST still fail closed.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(100, 10, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    let bad_op = GuestMessage::Op(OpRecord {
        op: 0x0014,
        payload: vec![0x01], // truncated hostile payload
    });
    assert!(
        bridge
            .handle_guest_message(bad_op, &mem, Some(&mut out), now)
            .is_err(),
        "malformed OP inside discarded_frame must fail closed"
    );
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(100, 11, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    assert!(
        bridge
            .handle_guest_message(GuestMessage::End { version: 99 }, &mem, Some(&mut out), now)
            .is_err(),
        "mismatched End version inside discarded_frame must fail closed"
    );

    // 4. In-flight PopupPlace(100) must be a clean no-op (zero OP_POPUP_PLACE).
    bridge
        .handle_guest_message(
            GuestMessage::PopupPlace(PopupPlace {
                popup_id: 100,
                anchor: [15.0, 25.0, 40.0, 24.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 180,
                height: 140,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("in-flight PopupPlace after PopupDismissed must be a clean no-op");

    let recorded = wait_for_sync_barrier(&mut bridge, &rx, &mut out);
    assert_eq!(
        recorded
            .iter()
            .filter(|m| m.op == control::OP_WINDOW_CREATE || m.op == control::OP_POPUP_PLACE)
            .count(),
        0,
        "discarded in-flight frame & PopupPlace must emit zero OP_WINDOW_CREATE / OP_POPUP_PLACE"
    );

    // 5. Cascading child popup dismissal: parent popup 200 + child 201.
    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 200,
                parent_window: 1,
                anchor: [10.0, 20.0, 40.0, 24.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 160,
                height: 120,
                grab: true,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 201,
                parent_window: 200,
                anchor: [150.0, 20.0, 10.0, 24.0],
                side: popup_side::RIGHT,
                align: popup_align::START,
                width: 140,
                height: 90,
                grab: false,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    assert_eq!(bridge.popup_count(), 2);
    let f200 = bridge.fresco_window_id(200).unwrap();
    let _ = wait_for_sync_barrier(&mut bridge, &rx, &mut out);

    let dismissed_200 = encode(&PopupDismissedEvent {
        window_id: f200,
        reason: popup_dismiss::FOCUS,
    })
    .unwrap();
    ev_tx
        .send(vec![(control::EV_POPUP_DISMISSED, dismissed_200)])
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && bridge.popup_count() > 0 {
        bridge.poll_fresco_events(&mut out, now).unwrap();
        if bridge.popup_count() > 0 {
            thread::sleep(Duration::from_millis(5));
        }
    }
    assert_eq!(bridge.popup_count(), 0);
    out.clear();
    let _ = wait_for_sync_barrier(&mut bridge, &rx, &mut out);

    // In-flight frame + PopupPlace for cascading child 201 must also drain cleanly.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(201, 1, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetRectRounded {
                node_id: 2,
                z: 0,
                x: 0.0,
                y: 0.0,
                w: 140.0,
                h: 90.0,
                radius: 6.0,
                rgba: [255, 255, 255, 255],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .unwrap();
    bridge
        .handle_guest_message(
            GuestMessage::PopupPlace(PopupPlace {
                popup_id: 201,
                anchor: [150.0, 20.0, 10.0, 24.0],
                side: popup_side::RIGHT,
                align: popup_align::START,
                width: 140,
                height: 90,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    assert!(bridge.fresco_window_id(201).is_none());
    let child_ops = wait_for_sync_barrier(&mut bridge, &rx, &mut out);
    assert_eq!(
        child_ops
            .iter()
            .filter(|m| m.op == control::OP_WINDOW_CREATE || m.op == control::OP_POPUP_PLACE)
            .count(),
        0
    );

    // 6. Clean popup_id reuse via subsequent PopupOpen(100) renders normally to frescod.
    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 100,
                parent_window: 1,
                anchor: [30.0, 40.0, 40.0, 24.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 160,
                height: 120,
                grab: true,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    assert_eq!(bridge.popup_count(), 1);
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(100, 1, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetRectRounded {
                node_id: 1,
                z: 0,
                x: 0.0,
                y: 0.0,
                w: 160.0,
                h: 120.0,
                radius: 8.0,
                rgba: [242, 244, 246, 255],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .unwrap();
    let reused_ops = wait_for_frame_ops(&rx);
    assert!(
        reused_ops
            .iter()
            .any(|m| m.op == control::OP_SCENE_NODE_SET),
        "reused popup_id=100 must emit real scene ops after PopupOpen"
    );

    drop(bridge);
    let _ = server_thread.join();
}

#[test]
fn t5_a_b3_event_resized_clamps_buffer_dims_above_max_surface_dim() {
    use fresco_protocol::WindowResizedEvent;
    use peregrinus_wire::MAX_SURFACE_DIM;

    let (mut bridge, _rx, ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let now = Instant::now();
    let fwin = bridge.ensure_window(1, 640, 480).unwrap();

    // Case 1: buffer_width > MAX_SURFACE_DIM (9000 x 5000) -> clamped to (8192, 5000).
    let ev1 = encode(&WindowResizedEvent {
        window_id: fwin,
        width: 4500.0,
        height: 2500.0,
        scale_milli: 2000,
        buffer_width: 9000,
        buffer_height: 5000,
    })
    .unwrap();
    // Case 2: buffer_width == 0, buffer_height > MAX_SURFACE_DIM -> clamped to (1, 8192).
    let ev2 = encode(&WindowResizedEvent {
        window_id: fwin,
        width: 100.0,
        height: 5000.0,
        scale_milli: 2000,
        buffer_width: 0,
        buffer_height: 10000,
    })
    .unwrap();
    ev_tx
        .send(vec![
            (control::EV_WINDOW_RESIZED, ev1),
            (control::EV_WINDOW_RESIZED, ev2),
        ])
        .unwrap();

    let mut out = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut polled = 0usize;
    while Instant::now() < deadline && polled < 2 {
        polled += bridge
            .poll_fresco_events(&mut out, now)
            .expect("clamped Event::Resized must not fail wire validation");
        if polled < 2 {
            thread::sleep(Duration::from_millis(5));
        }
    }
    assert_eq!(polled, 2);

    let mut cur = std::io::Cursor::new(&out);
    assert_eq!(
        HostMessage::read_from(&mut cur).unwrap(),
        Some(HostMessage::Input(InputEvent::Resize {
            window: 1,
            width: MAX_SURFACE_DIM,
            height: 5000,
        }))
    );
    assert_eq!(
        HostMessage::read_from(&mut cur).unwrap(),
        Some(HostMessage::Input(InputEvent::Resize {
            window: 1,
            width: 1,
            height: MAX_SURFACE_DIM,
        }))
    );

    drop(bridge);
    let _ = server_thread.join();
}

#[test]
fn t5_a_b4_serve_fen1_stream_v2_fails_closed_on_frescod_poll_error() {
    let (client_s, server_s) = UnixStream::pair().unwrap();
    client_s
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    server_s
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    // Custom mock frescod: replies to initial OP_APPEARANCE and OP_WINDOW_CREATE, then closes
    // its socket right after OP_WINDOW_PRESENT so post-END poll_fresco_events hits EOF/error.
    let srv_frescod = thread::spawn(move || {
        let mut conn = AqConn::wrap(server_s).unwrap();
        let mut next_win = 10u32;
        while let Ok(msg) = conn.recv_message() {
            match msg.op {
                control::OP_APPEARANCE => {
                    let reply = encode(&AppearancePayload {
                        scheme: 0,
                        high_contrast: false,
                        accent: 0,
                        text_size_milli: 1000,
                    })
                    .unwrap();
                    let _ = conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &reply);
                }
                control::OP_WINDOW_CREATE => {
                    let reply = encode(&WindowCreateReply {
                        window_id: next_win,
                        scale_milli: 1000,
                    })
                    .unwrap();
                    next_win += 1;
                    let _ = conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &reply);
                }
                control::OP_WINDOW_PRESENT => {
                    break;
                }
                _ => {}
            }
        }
    });

    let fresco = FrescoConn::wrap(client_s).unwrap();
    let mut bridge = FrescoBridge::new(fresco, FrescoBridgeConfig::default());
    let (mut guest, mut bridge_sock) = UnixStream::pair().unwrap();
    guest
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    bridge_sock
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut bridge_writer = bridge_sock.try_clone().unwrap();

    let srv = thread::spawn(move || {
        let mem = SliceGuestMemory::default();
        bridge.serve_fen1_stream_v2(&mut bridge_sock, &mut bridge_writer, &mem)
    });

    WindowHeader {
        window: 1,
        epoch: 1,
    }
    .write_to(&mut guest)
    .unwrap();
    guest.flush().unwrap();
    assert!(matches!(
        HostMessage::read_from(&mut guest).unwrap(),
        Some(HostMessage::Appearance(_))
    ));

    GuestMessage::Begin(frame_begin(1, 1, FEATURE_SCENE_V2))
        .write_to(&mut guest)
        .unwrap();
    GuestMessage::End { version: 1 }
        .write_to(&mut guest)
        .unwrap();
    guest.flush().unwrap();
    // Read Ack for frame 1, then send a no-op Cursor record so poll_fresco_events runs
    // after frescod has closed its socket.
    let _ = HostMessage::read_from(&mut guest).unwrap();
    let _ = srv_frescod.join();
    let _ = GuestMessage::PointerLock {
        window: 1,
        on: false,
    }
    .write_to(&mut guest);
    let _ = guest.flush();

    let res = srv.join().unwrap();
    assert!(
        res.is_err(),
        "serve_fen1_stream_v2 must fail closed when frescod disconnects, got {res:?}"
    );
}

#[test]
fn t5_a_r2_b1_blob_in_discarded_frame_reusable_by_live_window_and_oversized_fails_closed() {
    use peregrinus_wire::MAX_RECORD_BYTES;

    let (mut bridge, rx, ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let mem = SliceGuestMemory::default();
    let now = Instant::now();
    let mut out = Vec::new();

    // 1. Create parent window 1 and popup 100, then asynchronously dismiss popup 100.
    bridge.ensure_window(1, 640, 480).unwrap();
    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 100,
                parent_window: 1,
                anchor: [10.0, 20.0, 40.0, 24.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 160,
                height: 120,
                grab: true,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    let f100 = bridge.fresco_window_id(100).unwrap();
    let _ = wait_for_sync_barrier(&mut bridge, &rx, &mut out);

    let dismissed_100 = encode(&PopupDismissedEvent {
        window_id: f100,
        reason: popup_dismiss::PRESS_OUTSIDE,
    })
    .unwrap();
    ev_tx
        .send(vec![(control::EV_POPUP_DISMISSED, dismissed_100)])
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && bridge.popup_count() > 0 {
        bridge.poll_fresco_events(&mut out, now).unwrap();
        if bridge.popup_count() > 0 {
            thread::sleep(Duration::from_millis(5));
        }
    }
    assert_eq!(bridge.popup_count(), 0);
    out.clear();

    // 2. Send in-flight BEGIN(100) -> Blob(H) -> SlotSetBlob(H) -> END(1) on the dismissed popup.
    let pixels = vec![0x33u8; 2 * 2 * 4];
    let hash: [u8; 32] = Sha256::digest(&pixels).into();

    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(100, 1, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    bridge
        .handle_guest_message(GuestMessage::Blob(pixels), &mem, Some(&mut out), now)
        .unwrap();
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotSetBlob {
                slot_id: 1,
                sha256: hash,
                width: 2,
                height: 2,
                format: PixelFormat::Rgba8,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .unwrap();
    assert!(!bridge.has_active_frame());
    assert_eq!(
        bridge.texture_used_bytes(),
        0,
        "discarded_frame must not consume TextureBudget"
    );
    out.clear();

    // 3. Subsequent live window 1 frame references H via SlotSetBlob(H) WITHOUT resending Blob
    //    (matching Vaahana's connection-wide SentBlobCache invariant).
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    bridge
        .handle_guest_message(
            make_op(SceneOp::SlotSetBlob {
                slot_id: 1,
                sha256: hash,
                width: 2,
                height: 2,
                format: PixelFormat::Rgba8,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("Blob sent inside discarded_frame must remain cached for subsequent live frames");
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .unwrap();
    let mut cur = Cursor::new(&out);
    assert_eq!(
        HostMessage::read_from(&mut cur).unwrap(),
        Some(HostMessage::Ack(Ack::Holds {
            window: 1,
            epoch: 1,
            version: 1,
        }))
    );
    let live_ops = wait_for_frame_ops(&rx);
    assert!(
        live_ops.iter().any(|m| m.op == control::OP_SLOT_SET),
        "live SlotSetBlob(H) must upload & bind texture on frescod"
    );

    // 4. Oversized Blob (> MAX_RECORD_BYTES) inside discarded_frame must still fail closed
    //    and clear discarded_frame so the bridge is not wedged.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(100, 2, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    assert!(bridge.has_active_frame());
    let err = bridge
        .handle_guest_message(
            GuestMessage::Blob(vec![0u8; MAX_RECORD_BYTES + 1]),
            &mem,
            Some(&mut out),
            now,
        )
        .expect_err("oversized Blob inside discarded_frame must fail closed");
    assert!(
        matches!(err, BridgeError::Invalid(_)),
        "expected BridgeError::Invalid for oversized Blob, got {err:?}"
    );
    assert!(
        !bridge.has_active_frame(),
        "failed Blob inside discarded_frame must clear discarded_frame"
    );

    drop(bridge);
    let _ = server_thread.join();
}

#[test]
fn t5_a_r2_b2_inflight_cascading_popup_open_with_dismissed_parent_drains_cleanly() {
    let (mut bridge, rx, ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let mem = SliceGuestMemory::default();
    let now = Instant::now();
    let mut out = Vec::new();

    // 1. Create parent window 1 and popup 200, then asynchronously dismiss popup 200.
    bridge.ensure_window(1, 640, 480).unwrap();
    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 200,
                parent_window: 1,
                anchor: [10.0, 20.0, 40.0, 24.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 160,
                height: 120,
                grab: true,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    let f200 = bridge.fresco_window_id(200).unwrap();
    let _ = wait_for_sync_barrier(&mut bridge, &rx, &mut out);

    let dismissed_200 = encode(&PopupDismissedEvent {
        window_id: f200,
        reason: popup_dismiss::PRESS_OUTSIDE,
    })
    .unwrap();
    ev_tx
        .send(vec![(control::EV_POPUP_DISMISSED, dismissed_200)])
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && bridge.popup_count() > 0 {
        bridge.poll_fresco_events(&mut out, now).unwrap();
        if bridge.popup_count() > 0 {
            thread::sleep(Duration::from_millis(5));
        }
    }
    assert_eq!(bridge.popup_count(), 0);
    out.clear();
    let _ = wait_for_sync_barrier(&mut bridge, &rx, &mut out);

    // 2. Hostile invalid wire fields on PopupOpen MUST still fail closed even when
    //    parent_window is in dismissed_popups.
    let bad_zero_width = bridge.handle_guest_message(
        GuestMessage::PopupOpen(PopupOpen {
            popup_id: 201,
            parent_window: 200,
            anchor: [150.0, 20.0, 10.0, 24.0],
            side: popup_side::RIGHT,
            align: popup_align::START,
            width: 0,
            height: 90,
            grab: false,
        }),
        &mem,
        Some(&mut out),
        now,
    );
    assert!(
        bad_zero_width.is_err(),
        "PopupOpen with width=0 must fail closed even when parent_window is dismissed"
    );
    let bad_nan_anchor = bridge.handle_guest_message(
        GuestMessage::PopupOpen(PopupOpen {
            popup_id: 201,
            parent_window: 200,
            anchor: [f32::NAN, 20.0, 10.0, 24.0],
            side: popup_side::RIGHT,
            align: popup_align::START,
            width: 140,
            height: 90,
            grab: false,
        }),
        &mem,
        Some(&mut out),
        now,
    );
    assert!(
        bad_nan_anchor.is_err(),
        "PopupOpen with NaN anchor must fail closed even when parent_window is dismissed"
    );
    assert!(out.is_empty());

    // 3. Valid in-flight cascading PopupOpen(child=201, parent=200) must return Ok(None),
    //    emit PopupEvent::Dismissed(201, PARENT), and emit zero OP_POPUP_CREATE / OP_WINDOW_CREATE.
    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 201,
                parent_window: 200,
                anchor: [150.0, 20.0, 10.0, 24.0],
                side: popup_side::RIGHT,
                align: popup_align::START,
                width: 140,
                height: 90,
                grab: false,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("in-flight cascading PopupOpen with dismissed parent must drain cleanly");
    assert_eq!(bridge.popup_count(), 0);
    assert!(bridge.fresco_window_id(201).is_none());

    let mut cur = Cursor::new(&out);
    assert_eq!(
        HostMessage::read_from(&mut cur).unwrap(),
        Some(HostMessage::PopupEvent(PopupEvent::Dismissed {
            popup_id: 201,
            reason: popup_dismiss::PARENT,
        }))
    );
    out.clear();

    // 4. Subsequent in-flight BEGIN(201)..OP..END, PopupPlace(201), and PopupClose(201)
    //    must all drain cleanly with zero zombie window creation.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(201, 1, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetRectRounded {
                node_id: 1,
                z: 0,
                x: 0.0,
                y: 0.0,
                w: 140.0,
                h: 90.0,
                radius: 6.0,
                rgba: [242, 244, 246, 255],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .unwrap();
    bridge
        .handle_guest_message(
            GuestMessage::PopupPlace(PopupPlace {
                popup_id: 201,
                anchor: [155.0, 22.0, 10.0, 24.0],
                side: popup_side::RIGHT,
                align: popup_align::START,
                width: 140,
                height: 90,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    bridge
        .handle_guest_message(
            GuestMessage::PopupClose { popup_id: 201 },
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();

    let mut cur = Cursor::new(&out);
    assert_eq!(
        HostMessage::read_from(&mut cur).unwrap(),
        Some(HostMessage::Ack(Ack::Holds {
            window: 201,
            epoch: 1,
            version: 1,
        }))
    );
    assert!(bridge.fresco_window_id(201).is_none());
    assert!(!bridge.has_active_frame());

    let recorded = wait_for_sync_barrier(&mut bridge, &rx, &mut out);
    assert_eq!(
        recorded
            .iter()
            .filter(|m| matches!(
                m.op,
                control::OP_POPUP_CREATE | control::OP_WINDOW_CREATE | control::OP_POPUP_PLACE
            ))
            .count(),
        0,
        "cascading dismissed-parent PopupOpen and in-flight ops must emit zero Fresco popup/window ops"
    );

    drop(bridge);
    let _ = server_thread.join();
}

#[test]
fn t5_a_r2_b3_popup_close_clears_discarded_frame_and_allows_next_begin() {
    let (mut bridge, rx, ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let mem = SliceGuestMemory::default();
    let now = Instant::now();
    let mut out = Vec::new();

    // 1. Create parent window 1 and popup 300, then asynchronously dismiss popup 300.
    bridge.ensure_window(1, 640, 480).unwrap();
    bridge
        .handle_guest_message(
            GuestMessage::PopupOpen(PopupOpen {
                popup_id: 300,
                parent_window: 1,
                anchor: [10.0, 20.0, 40.0, 24.0],
                side: popup_side::BELOW,
                align: popup_align::START,
                width: 160,
                height: 120,
                grab: true,
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    let f300 = bridge.fresco_window_id(300).unwrap();
    let _ = wait_for_sync_barrier(&mut bridge, &rx, &mut out);

    let dismissed_300 = encode(&PopupDismissedEvent {
        window_id: f300,
        reason: popup_dismiss::PRESS_OUTSIDE,
    })
    .unwrap();
    ev_tx
        .send(vec![(control::EV_POPUP_DISMISSED, dismissed_300)])
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && bridge.popup_count() > 0 {
        bridge.poll_fresco_events(&mut out, now).unwrap();
        if bridge.popup_count() > 0 {
            thread::sleep(Duration::from_millis(5));
        }
    }
    assert_eq!(bridge.popup_count(), 0);
    out.clear();

    // 2. Enter discarded_frame on popup 300, then close popup 300 before END.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(300, 1, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    assert!(bridge.has_active_frame());

    bridge
        .handle_guest_message(
            GuestMessage::PopupClose { popup_id: 300 },
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    assert!(
        !bridge.has_active_frame(),
        "PopupClose(300) must clear discarded_frame for popup 300"
    );

    // 3. Next BEGIN(1) .. OP .. END on live window 1 must succeed cleanly.
    bridge
        .handle_guest_message(
            GuestMessage::Begin(frame_begin(1, 1, FEATURE_SCENE_V2)),
            &mem,
            Some(&mut out),
            now,
        )
        .expect("BEGIN(1) after PopupClose(dismissed) must not fail with nested BEGIN");
    bridge
        .handle_guest_message(
            make_op(SceneOp::NodeSetRectRounded {
                node_id: 1,
                z: 0,
                x: 0.0,
                y: 0.0,
                w: 320.0,
                h: 240.0,
                radius: 8.0,
                rgba: [255, 255, 255, 255],
            }),
            &mem,
            Some(&mut out),
            now,
        )
        .unwrap();
    bridge
        .handle_guest_message(GuestMessage::End { version: 1 }, &mem, Some(&mut out), now)
        .unwrap();
    assert!(!bridge.has_active_frame());

    let mut cur = Cursor::new(&out);
    assert_eq!(
        HostMessage::read_from(&mut cur).unwrap(),
        Some(HostMessage::Ack(Ack::Holds {
            window: 1,
            epoch: 1,
            version: 1,
        }))
    );
    let live_ops = wait_for_frame_ops(&rx);
    assert!(
        live_ops.iter().any(|m| m.op == control::OP_SCENE_NODE_SET),
        "live window 1 frame must emit real scene ops after PopupClose cleared discarded_frame"
    );

    drop(bridge);
    let _ = server_thread.join();
}

#[test]
fn t5_a_r2_n1_serve_fen1_stream_v2_buffered_writer_clean_guest_disconnect_returns_ok() {
    let (client_s, server_s) = UnixStream::pair().unwrap();
    client_s
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    server_s
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    // Synchronization channel ensuring guest closes its socket before mock frescod replies to
    // OP_WINDOW_CREATE so the subsequent Ack fits inside BufWriter and hits BrokenPipe in flush().
    let (proceed_tx, proceed_rx) = mpsc::channel::<()>();
    let srv_frescod = thread::spawn(move || {
        let mut conn = AqConn::wrap(server_s).unwrap();
        let mut next_win = 10u32;
        while let Ok(msg) = conn.recv_message() {
            match msg.op {
                control::OP_APPEARANCE => {
                    let reply = encode(&AppearancePayload {
                        scheme: 0,
                        high_contrast: false,
                        accent: 0,
                        text_size_milli: 1000,
                    })
                    .unwrap();
                    let _ = conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &reply);
                }
                control::OP_WINDOW_CREATE => {
                    let _ = proceed_rx.recv_timeout(Duration::from_secs(5));
                    let reply = encode(&WindowCreateReply {
                        window_id: next_win,
                        scale_milli: 1000,
                    })
                    .unwrap();
                    next_win += 1;
                    let _ = conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &reply);
                }
                _ => {}
            }
        }
    });

    let fresco = FrescoConn::wrap(client_s).unwrap();
    let mut bridge = FrescoBridge::new(fresco, FrescoBridgeConfig::default());
    let (mut guest, mut bridge_sock) = UnixStream::pair().unwrap();
    guest
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    bridge_sock
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let raw_writer = bridge_sock.try_clone().unwrap();
    let mut buf_writer = std::io::BufWriter::with_capacity(64 * 1024, raw_writer);

    let srv = thread::spawn(move || {
        let mem = SliceGuestMemory::default();
        let res = bridge.serve_fen1_stream_v2(&mut bridge_sock, &mut buf_writer, &mem);
        drop(bridge);
        res
    });

    WindowHeader {
        window: 1,
        epoch: 1,
    }
    .write_to(&mut guest)
    .unwrap();
    guest.flush().unwrap();
    assert!(matches!(
        HostMessage::read_from(&mut guest).unwrap(),
        Some(HostMessage::Appearance(_))
    ));

    // Send a frame and immediately close the guest socket before the host flushes Ack.
    GuestMessage::Begin(frame_begin(1, 1, FEATURE_SCENE_V2))
        .write_to(&mut guest)
        .unwrap();
    GuestMessage::End { version: 1 }
        .write_to(&mut guest)
        .unwrap();
    guest.flush().unwrap();
    drop(guest);

    // Unblock OP_WINDOW_CREATE reply now that the guest peer is deterministically closed.
    let _ = proceed_tx.send(());

    let res = srv.join().unwrap();
    assert!(
        res.is_ok(),
        "serve_fen1_stream_v2 with BufWriter<UnixStream> must return Ok on clean guest disconnect, got {res:?}"
    );
    let _ = srv_frescod.join();
}

// ---------------------------------------------------------------------------
// Part 3 Tests: R8 Glyph Atlases, Twin-Slot Pairing, GlyphRun & TexturePersp
// ---------------------------------------------------------------------------

fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

fn send_frame_ops(
    bridge: &mut FrescoBridge,
    window: u32,
    version: u64,
    features: u32,
    blobs: Vec<Vec<u8>>,
    ops: Vec<SceneOp>,
) -> Result<(), BridgeError> {
    let mem = SliceGuestMemory::default();
    let now = Instant::now();
    let mut out = Vec::new();
    bridge.handle_guest_message(
        GuestMessage::Begin(frame_begin(window, version, features)),
        &mem,
        Some(&mut out),
        now,
    )?;
    for blob in blobs {
        bridge.handle_guest_message(GuestMessage::Blob(blob), &mem, Some(&mut out), now)?;
    }
    for op in ops {
        bridge.handle_guest_message(make_op(op), &mem, Some(&mut out), now)?;
    }
    bridge.handle_guest_message(GuestMessage::End { version }, &mem, Some(&mut out), now)?;
    Ok(())
}

fn recv_until_op(rx: &mpsc::Receiver<RecordedWire>, stop_ops: &[u16]) -> Vec<RecordedWire> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut out = Vec::new();
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            panic!("timed out waiting for Fresco wire op in {stop_ops:?}; got {} records", out.len());
        }
        let msg = rx
            .recv_timeout(rem)
            .expect("mock frescod channel closed before expected op");
        let done = stop_ops.contains(&msg.op);
        out.push(msg);
        if done {
            break;
        }
    }
    out
}

fn recv_frame_wire(rx: &mpsc::Receiver<RecordedWire>) -> Vec<RecordedWire> {
    recv_until_op(
        rx,
        &[
            control::OP_WINDOW_PRESENT,
            control::OP_WINDOW_PRESENT_DAMAGE,
        ],
    )
}

fn collect_slot_sets(wire: &[RecordedWire]) -> Vec<SlotSetPayload> {
    wire.iter()
        .filter(|w| w.op == control::OP_SLOT_SET)
        .map(|w| decode(&w.payload).expect("decode SlotSetPayload"))
        .collect()
}

fn collect_slot_clears(wire: &[RecordedWire]) -> Vec<SlotClearPayload> {
    wire.iter()
        .filter(|w| w.op == control::OP_SLOT_CLEAR)
        .map(|w| decode(&w.payload).expect("decode SlotClearPayload"))
        .collect()
}

fn collect_slot_shm_sets(wire: &[RecordedWire]) -> Vec<SlotSetShmPayload> {
    wire.iter()
        .filter(|w| w.op == control::OP_SLOT_SET_SHM)
        .map(|w| decode(&w.payload).expect("decode SlotSetShmPayload"))
        .collect()
}

#[test]
fn r8_slot_set_blob_update_region_budget_and_hostile_rejections() {
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    // Enable SHM slots to prove R8 ALWAYS bypasses ShmSlotRing!
    bridge.set_shm_slots(true, 2);
    let feats = FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN;

    // 1. Bind 51 x 37 odd-sized R8 atlas (1_887 bytes == 1 B/px, NOT 4 B/px).
    let r8_pixels = vec![0x42u8; 51 * 37];
    let r8_hash = sha256_bytes(&r8_pixels);
    send_frame_ops(
        &mut bridge,
        1,
        1,
        feats,
        vec![r8_pixels],
        vec![SceneOp::SlotSetBlob {
            slot_id: 10,
            width: 51,
            height: 37,
            format: PixelFormat::R8,
            sha256: r8_hash,
        }],
    )
    .expect("R8 SlotSetBlob");

    assert_eq!(
        bridge.texture_used_bytes(),
        (51 * 37) as u64,
        "R8 slot must be budgeted at 1 B/px"
    );
    let wire1 = recv_frame_wire(&rx);
    let slot_sets = collect_slot_sets(&wire1);
    assert_eq!(slot_sets.len(), 1);
    assert_eq!(
        slot_sets[0].kind,
        SlotKind::Texture(fresco_protocol::TextureDesc {
            width: 51,
            height: 37,
            format: TextureFormat::R8Unorm,
        })
    );
    let r8_fslot = slot_sets[0].slot_id;
    assert!(collect_slot_shm_sets(&wire1).is_empty(), "R8 must bypass SHM ring");
    assert!(
        wire1.iter().all(|w| w.op != control::OP_SCENE_NODE_SET),
        "R8 atlas must not auto-install ATRIUM_CORE_TEXTURE"
    );
    assert!(
        wire1.iter().any(|w| w.op == control::OP_WINDOW_PRESENT),
        "R8 upload must present full window"
    );

    // 2. Incremental SlotUpdateRegion on odd sub-rect (7, 5, 3, 5) = 15 bytes.
    let patch: Vec<u8> = (1u8..=15).collect();
    send_frame_ops(
        &mut bridge,
        1,
        2,
        feats,
        vec![],
        vec![SceneOp::SlotUpdateRegion {
            slot_id: 10,
            x: 7,
            y: 5,
            width: 3,
            height: 5,
            format: PixelFormat::R8,
            pixels: patch.clone(),
        }],
    )
    .expect("R8 SlotUpdateRegion");

    let wire2 = recv_frame_wire(&rx);
    let upd: Vec<SlotUpdateRegionPayload> = wire2
        .iter()
        .filter(|w| w.op == control::OP_SLOT_UPDATE_REGION)
        .map(|w| decode(&w.payload).expect("decode SlotUpdateRegionPayload"))
        .collect();
    assert_eq!(upd.len(), 1);
    assert_eq!(upd[0].slot_id, r8_fslot);
    assert_eq!((upd[0].dst_x, upd[0].dst_y, upd[0].width, upd[0].height), (7, 5, 3, 5));
    assert_eq!(upd[0].bytes, patch);
    assert!(
        wire2.iter().any(|w| w.op == control::OP_WINDOW_PRESENT),
        "R8 SlotUpdateRegion must trigger OP_WINDOW_PRESENT"
    );
    assert!(
        wire2
            .iter()
            .all(|w| w.op != control::OP_WINDOW_PRESENT_DAMAGE),
        "R8 SlotUpdateRegion must not scissor to damage"
    );

    // 3. Hostile / negative controls:
    // 3a. SlotUpdateRegion(Rgba8) on R8 slot -> format mismatch error.
    let err = send_frame_ops(
        &mut bridge,
        1,
        3,
        feats,
        vec![],
        vec![SceneOp::SlotUpdateRegion {
            slot_id: 10,
            x: 0,
            y: 0,
            width: 2,
            height: 2,
            format: PixelFormat::Rgba8,
            pixels: vec![0xFF; 16],
        }],
    );
    assert!(err.is_err(), "RGBA8 patch on R8 slot must fail closed");

    // 3b. SlotUpdateRegion(R8) without FEATURE_GLYPH_RUN -> rejected.
    let err = send_frame_ops(
        &mut bridge,
        1,
        4,
        FEATURE_SCENE_V2,
        vec![],
        vec![SceneOp::SlotUpdateRegion {
            slot_id: 10,
            x: 0,
            y: 0,
            width: 2,
            height: 2,
            format: PixelFormat::R8,
            pixels: vec![0xAA; 4],
        }],
    );
    assert!(err.is_err(), "R8 SlotUpdateRegion without FEATURE_GLYPH_RUN must fail");

    // 3c. SlotSetBlob(R8) without FEATURE_GLYPH_RUN -> rejected.
    let small_r8 = vec![0x11u8; 16];
    let small_hash = sha256_bytes(&small_r8);
    let err = send_frame_ops(
        &mut bridge,
        1,
        5,
        FEATURE_SCENE_V2,
        vec![small_r8],
        vec![SceneOp::SlotSetBlob {
            slot_id: 11,
            width: 4,
            height: 4,
            format: PixelFormat::R8,
            sha256: small_hash,
        }],
    );
    assert!(err.is_err(), "R8 SlotSetBlob without FEATURE_GLYPH_RUN must fail");
    assert_eq!(bridge.texture_used_bytes(), (51 * 37) as u64);

    // 3d. SlotSetBlob(R8) exceeding MAX_BAND_BYTES (4096 x 4096 = 16_777_216 > 16_773_120) -> rejected, budget untouched.
    let err = send_frame_ops(
        &mut bridge,
        1,
        6,
        feats,
        vec![],
        vec![SceneOp::SlotSetBlob {
            slot_id: 12,
            width: 4096,
            height: 4096,
            format: PixelFormat::R8,
            sha256: [0x99; 32],
        }],
    );
    assert!(err.is_err(), "R8 > MAX_BAND_BYTES must fail closed");
    assert_eq!(bridge.texture_used_bytes(), (51 * 37) as u64);

    // 3e. Bind an RGBA8 slot (SHM off) and verify SlotUpdateRegion(R8) on RGBA8 slot is rejected.
    bridge.set_shm_slots(false, 2);
    let rgba_px = vec![0x55u8; 4 * 4 * 4];
    let rgba_hash = sha256_bytes(&rgba_px);
    send_frame_ops(
        &mut bridge,
        1,
        7,
        feats,
        vec![rgba_px],
        vec![SceneOp::SlotSetBlob {
            slot_id: 20,
            width: 4,
            height: 4,
            format: PixelFormat::Rgba8,
            sha256: rgba_hash,
        }],
    )
    .expect("RGBA8 SlotSetBlob");
    let _ = recv_frame_wire(&rx);
    assert_eq!(
        bridge.texture_used_bytes(),
        (51 * 37 + 4 * 4 * 4) as u64
    );

    let err = send_frame_ops(
        &mut bridge,
        1,
        8,
        feats,
        vec![],
        vec![SceneOp::SlotUpdateRegion {
            slot_id: 20,
            x: 0,
            y: 0,
            width: 2,
            height: 2,
            format: PixelFormat::R8,
            pixels: vec![0xAA; 4],
        }],
    );
    assert!(err.is_err(), "R8 patch on RGBA8 slot must fail closed");

    // 3f. NodeSetSurface on R8 slot -> rejected.
    let err = send_frame_ops(
        &mut bridge,
        1,
        9,
        feats,
        vec![],
        vec![SceneOp::NodeSetSurface {
            node_id: 1,
            z: 0,
            x: 0,
            y: 0,
            width: 51,
            height: 37,
            slot_id: 10,
        }],
    );
    assert!(err.is_err(), "NodeSetSurface on R8 slot must fail closed");

    // 3g. SlotClear releases exact R8 budget.
    send_frame_ops(
        &mut bridge,
        1,
        10,
        feats,
        vec![],
        vec![SceneOp::SlotClear { slot_id: 10 }],
    )
    .expect("SlotClear R8");
    let _ = recv_frame_wire(&rx);
    assert_eq!(bridge.texture_used_bytes(), (4 * 4 * 4) as u64);

    drop(bridge);
    let _ = server_thread.join();
}

#[test]
fn color_emoji_twin_slot_pairing_all_orders_rebinds_and_shm() {
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let feats = FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN;

    let r8_small = vec![0x22u8; 16 * 16];
    let r8_small_hash = sha256_bytes(&r8_small);
    let rgba_small = vec![0x88u8; 8 * 8 * 4];
    let rgba_small_hash = sha256_bytes(&rgba_small);

    // Order A: bind R8 S=1 first, then RGBA8 S ^ XOR.
    let s_a = 1u32;
    let s_a_twin = s_a ^ COLOR_ATLAS_SLOT_XOR;
    send_frame_ops(
        &mut bridge,
        1,
        1,
        feats,
        vec![r8_small.clone(), rgba_small.clone()],
        vec![
            SceneOp::SlotSetBlob {
                slot_id: s_a,
                width: 16,
                height: 16,
                format: PixelFormat::R8,
                sha256: r8_small_hash,
            },
            SceneOp::SlotSetBlob {
                slot_id: s_a_twin,
                width: 8,
                height: 8,
                format: PixelFormat::Rgba8,
                sha256: rgba_small_hash,
            },
        ],
    )
    .expect("Order A pair");
    let sets_a = collect_slot_sets(&recv_frame_wire(&rx));
    assert_eq!(sets_a.len(), 2);
    let fslot_a_r8 = sets_a[0].slot_id;
    let fslot_a_rgba = sets_a[1].slot_id;
    assert_eq!(fslot_a_rgba, color_atlas_slot(fslot_a_r8));

    // Order B: bind RGBA8 S_b ^ XOR first, then R8 S_b.
    let s_b = 2u32;
    let s_b_twin = s_b ^ COLOR_ATLAS_SLOT_XOR;
    send_frame_ops(
        &mut bridge,
        1,
        2,
        feats,
        vec![],
        vec![
            SceneOp::SlotSetBlob {
                slot_id: s_b_twin,
                width: 8,
                height: 8,
                format: PixelFormat::Rgba8,
                sha256: rgba_small_hash,
            },
            SceneOp::SlotSetBlob {
                slot_id: s_b,
                width: 16,
                height: 16,
                format: PixelFormat::R8,
                sha256: r8_small_hash,
            },
        ],
    )
    .expect("Order B pair");
    let sets_b = collect_slot_sets(&recv_frame_wire(&rx));
    assert_eq!(sets_b.len(), 2);
    let fslot_b_rgba = sets_b[0].slot_id;
    let fslot_b_r8 = sets_b[1].slot_id;
    assert_eq!(fslot_b_rgba, color_atlas_slot(fslot_b_r8));
    assert_ne!(fslot_a_r8, fslot_b_r8);

    // Rebind R8 S_a with larger dims (32x32) -> preserves exact paired fslot with ZERO OP_SLOT_CLEAR.
    let r8_grown = vec![0x33u8; 32 * 32];
    let r8_grown_hash = sha256_bytes(&r8_grown);
    send_frame_ops(
        &mut bridge,
        1,
        3,
        feats,
        vec![r8_grown],
        vec![SceneOp::SlotSetBlob {
            slot_id: s_a,
            width: 32,
            height: 32,
            format: PixelFormat::R8,
            sha256: r8_grown_hash,
        }],
    )
    .expect("rebind grow R8");
    let wire_grow = recv_frame_wire(&rx);
    assert!(
        collect_slot_clears(&wire_grow).is_empty(),
        "in-place rebind must emit zero OP_SLOT_CLEAR"
    );
    let sets_grow = collect_slot_sets(&wire_grow);
    assert_eq!(sets_grow.len(), 1);
    assert_eq!(sets_grow[0].slot_id, fslot_a_r8);

    // SLOT_CLEAR one half (s_a_twin) then rebind -> restores exact XOR pairing.
    send_frame_ops(
        &mut bridge,
        1,
        4,
        feats,
        vec![],
        vec![
            SceneOp::SlotClear { slot_id: s_a_twin },
            SceneOp::SlotSetBlob {
                slot_id: s_a_twin,
                width: 8,
                height: 8,
                format: PixelFormat::Rgba8,
                sha256: rgba_small_hash,
            },
        ],
    )
    .expect("clear twin & rebind");
    let wire_rebind_twin = recv_frame_wire(&rx);
    assert_eq!(collect_slot_clears(&wire_rebind_twin)[0].slot_id, fslot_a_rgba);
    assert_eq!(collect_slot_sets(&wire_rebind_twin)[0].slot_id, fslot_a_rgba);

    // SLOT_CLEAR the other half (s_a) then rebind -> restores exact XOR pairing.
    send_frame_ops(
        &mut bridge,
        1,
        5,
        feats,
        vec![],
        vec![
            SceneOp::SlotClear { slot_id: s_a },
            SceneOp::SlotSetBlob {
                slot_id: s_a,
                width: 16,
                height: 16,
                format: PixelFormat::R8,
                sha256: r8_small_hash,
            },
        ],
    )
    .expect("clear primary & rebind");
    let wire_rebind_pri = recv_frame_wire(&rx);
    assert_eq!(collect_slot_clears(&wire_rebind_pri)[0].slot_id, fslot_a_r8);
    assert_eq!(collect_slot_sets(&wire_rebind_pri)[0].slot_id, fslot_a_r8);

    // SLOT_CLEAR both halves then rebind -> allocates fresh paired IDs.
    send_frame_ops(
        &mut bridge,
        1,
        6,
        feats,
        vec![],
        vec![
            SceneOp::SlotClear { slot_id: s_a },
            SceneOp::SlotClear { slot_id: s_a_twin },
            SceneOp::SlotSetBlob {
                slot_id: s_a,
                width: 16,
                height: 16,
                format: PixelFormat::R8,
                sha256: r8_small_hash,
            },
            SceneOp::SlotSetBlob {
                slot_id: s_a_twin,
                width: 8,
                height: 8,
                format: PixelFormat::Rgba8,
                sha256: rgba_small_hash,
            },
        ],
    )
    .expect("clear both & rebind");
    let sets_fresh = collect_slot_sets(&recv_frame_wire(&rx));
    assert_eq!(sets_fresh.len(), 2);
    assert_ne!(sets_fresh[0].slot_id, fslot_a_r8);
    assert_eq!(sets_fresh[1].slot_id, color_atlas_slot(sets_fresh[0].slot_id));

    // Multi-window isolation: Window 2 binds identical guest slot IDs (s_a, s_a_twin).
    // All 4 Fresco slot IDs across Window 1 & Window 2 must be distinct and each pair XOR-matched!
    send_frame_ops(
        &mut bridge,
        2,
        1,
        feats,
        vec![],
        vec![
            SceneOp::SlotSetBlob {
                slot_id: s_a,
                width: 16,
                height: 16,
                format: PixelFormat::R8,
                sha256: r8_small_hash,
            },
            SceneOp::SlotSetBlob {
                slot_id: s_a_twin,
                width: 8,
                height: 8,
                format: PixelFormat::Rgba8,
                sha256: rgba_small_hash,
            },
        ],
    )
    .expect("window 2 twin pair");
    let sets_w2 = collect_slot_sets(&recv_frame_wire(&rx));
    assert_eq!(sets_w2.len(), 2);
    assert_eq!(sets_w2[1].slot_id, color_atlas_slot(sets_w2[0].slot_id));
    assert_ne!(sets_w2[0].slot_id, sets_fresh[0].slot_id);
    assert_ne!(sets_w2[1].slot_id, sets_fresh[1].slot_id);

    // Multi-band -> single-band rebind while twin is bound:
    // Upload multi-band RGBA8 surface (2048 x 2100 * 4 = 17_203_200 > MAX_BAND_BYTES = 2 bands)
    // on guest slot s_c = 3, then bind twin s_c ^ XOR as single-band R8, then shrink s_c to 8x8.
    let s_c = 3u32;
    let s_c_twin = s_c ^ COLOR_ATLAS_SLOT_XOR;
    let multi_rgba = vec![0x11u8; 2048 * 2100 * 4];
    bridge
        .upload_rgba_surface(1, s_c, 2048, 2100, multi_rgba, None)
        .expect("multi-band upload");
    let wire_mb = recv_until_op(&rx, &[control::OP_SCENE_FRAME_END]);
    let mb_sets = collect_slot_sets(&wire_mb);
    assert_eq!(mb_sets.len(), 2, "2048x2100 RGBA8 must span 2 bands");
    let mb_fslots = [mb_sets[0].slot_id, mb_sets[1].slot_id];

    send_frame_ops(
        &mut bridge,
        1,
        7,
        feats,
        vec![],
        vec![
            SceneOp::SlotSetBlob {
                slot_id: s_c_twin,
                width: 16,
                height: 16,
                format: PixelFormat::R8,
                sha256: r8_small_hash,
            },
            SceneOp::SlotSetBlob {
                slot_id: s_c,
                width: 8,
                height: 8,
                format: PixelFormat::Rgba8,
                sha256: rgba_small_hash,
            },
        ],
    )
    .expect("multi-band shrink to paired single-band");
    let wire_shrink = recv_frame_wire(&rx);
    let shrink_sets = collect_slot_sets(&wire_shrink);
    assert_eq!(shrink_sets.len(), 2);
    let c_twin_fslot = shrink_sets[0].slot_id;
    let c_shrunk_fslot = shrink_sets[1].slot_id;
    assert_eq!(c_shrunk_fslot, color_atlas_slot(c_twin_fslot));
    let shrink_clears: Vec<u32> = collect_slot_clears(&wire_shrink)
        .iter()
        .map(|c| c.slot_id)
        .collect();
    assert!(shrink_clears.contains(&mb_fslots[0]));
    assert!(shrink_clears.contains(&mb_fslots[1]));

    // use_shm_slots = true tests:
    bridge.set_shm_slots(true, 2);
    // (a) R8 s_d bound first, then RGBA8 s_d ^ XOR -> bypasses ShmSlotRing so incremental
    //     SlotUpdateRegion on the color-emoji RGBA8 atlas succeeds!
    let s_d = 4u32;
    let s_d_twin = s_d ^ COLOR_ATLAS_SLOT_XOR;
    send_frame_ops(
        &mut bridge,
        1,
        8,
        feats,
        vec![],
        vec![
            SceneOp::SlotSetBlob {
                slot_id: s_d,
                width: 16,
                height: 16,
                format: PixelFormat::R8,
                sha256: r8_small_hash,
            },
            SceneOp::SlotSetBlob {
                slot_id: s_d_twin,
                width: 8,
                height: 8,
                format: PixelFormat::Rgba8,
                sha256: rgba_small_hash,
            },
            SceneOp::SlotUpdateRegion {
                slot_id: s_d_twin,
                x: 2,
                y: 2,
                width: 2,
                height: 2,
                format: PixelFormat::Rgba8,
                pixels: vec![0xEE; 16],
            },
        ],
    )
    .expect("SHM-enabled R8 + RGBA8 twin + SlotUpdateRegion");
    let wire_d = recv_frame_wire(&rx);
    let sets_d = collect_slot_sets(&wire_d);
    assert_eq!(sets_d.len(), 2);
    assert_eq!(sets_d[1].slot_id, color_atlas_slot(sets_d[0].slot_id));
    assert!(
        collect_slot_shm_sets(&wire_d).is_empty(),
        "RGBA8 color-emoji twin of R8 atlas must bypass ShmSlotRing"
    );
    let upd_d: Vec<SlotUpdateRegionPayload> = wire_d
        .iter()
        .filter(|w| w.op == control::OP_SLOT_UPDATE_REGION)
        .map(|w| decode(&w.payload).expect("decode SlotUpdateRegionPayload"))
        .collect();
    assert_eq!(
        upd_d.len(),
        1,
        "expected exactly 1 OP_SLOT_UPDATE_REGION on RGBA8 color-emoji twin s_d_twin"
    );
    assert_eq!(upd_d[0].slot_id, sets_d[1].slot_id);
    assert_eq!(
        (upd_d[0].dst_x, upd_d[0].dst_y, upd_d[0].width, upd_d[0].height),
        (2, 2, 2, 2)
    );
    assert_eq!(upd_d[0].bytes, vec![0xEE; 16]);

    // (b) RGBA8 s_e ^ XOR bound first via SHM ring, then R8 s_e -> pairs to shm_fslot ^ XOR!
    //     Then switch s_e ^ XOR from SHM ring to R8 -> must NOT emit OP_SLOT_CLEAR(X) + OP_SLOT_SET(X).
    let s_e = 5u32;
    let s_e_twin = s_e ^ COLOR_ATLAS_SLOT_XOR;
    send_frame_ops(
        &mut bridge,
        1,
        9,
        feats,
        vec![],
        vec![
            SceneOp::SlotSetBlob {
                slot_id: s_e_twin,
                width: 8,
                height: 8,
                format: PixelFormat::Rgba8,
                sha256: rgba_small_hash,
            },
            SceneOp::SlotSetBlob {
                slot_id: s_e,
                width: 16,
                height: 16,
                format: PixelFormat::R8,
                sha256: r8_small_hash,
            },
        ],
    )
    .expect("SHM ring first then R8 twin");
    let wire_e = recv_frame_wire(&rx);
    let shm_e = collect_slot_shm_sets(&wire_e);
    let sets_e = collect_slot_sets(&wire_e);
    assert_eq!(shm_e.len(), 1);
    assert_eq!(sets_e.len(), 1);
    assert_eq!(sets_e[0].slot_id, color_atlas_slot(shm_e[0].slot_id));
    let shm_e_fslot = shm_e[0].slot_id;

    // Now rebind s_e_twin (currently SHM ring at shm_e_fslot) as R8 -> reuses shm_e_fslot with ZERO OP_SLOT_CLEAR!
    send_frame_ops(
        &mut bridge,
        1,
        10,
        feats,
        vec![],
        vec![SceneOp::SlotSetBlob {
            slot_id: s_e_twin,
            width: 16,
            height: 16,
            format: PixelFormat::R8,
            sha256: r8_small_hash,
        }],
    )
    .expect("SHM to R8 in-place rebind");
    let wire_e2 = recv_frame_wire(&rx);
    assert!(
        collect_slot_clears(&wire_e2).is_empty(),
        "SHM -> R8 in-place rebind on same slot ID must not emit OP_SLOT_CLEAR"
    );
    let sets_e2 = collect_slot_sets(&wire_e2);
    assert_eq!(sets_e2.len(), 1);
    assert_eq!(sets_e2[0].slot_id, shm_e_fslot);

    drop(bridge);
    let _ = server_thread.join();
}

#[test]
fn node_set_glyph_run_translation_srgb_color_emoji_and_hostile() {
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let feats = FEATURE_SCENE_V2 | FEATURE_GLYPH_RUN;

    let r8 = vec![0x7Fu8; 256 * 128];
    let r8_hash = sha256_bytes(&r8);
    let rgba_twin = vec![0xFFu8; 128 * 64 * 4];
    let rgba_twin_hash = sha256_bytes(&rgba_twin);

    let atlas_slot = 7u32;
    let color_slot = atlas_slot ^ COLOR_ATLAS_SLOT_XOR;
    let srgb_ink = [0x9E, 0x66, 0x28, 0xCC]; // Atrium bronze @ 80% alpha
    let glyphs = vec![
        WireGlyphInstance {
            dx: 0.0,
            dy: 0.0,
            atlas_u: 4,
            atlas_v: 8,
            atlas_w: 10,
            atlas_h: 14,
            bearing_x: 1.0,
            bearing_y: -11.0,
        },
        WireGlyphInstance {
            dx: 12.0,
            dy: 0.5,
            atlas_u: GLYPH_COLOR_FLAG | 16,
            atlas_v: 16,
            atlas_w: 24,
            atlas_h: 24,
            bearing_x: 0.0,
            bearing_y: -20.0,
        },
    ];

    send_frame_ops(
        &mut bridge,
        1,
        1,
        feats,
        vec![r8, rgba_twin],
        vec![
            SceneOp::SlotSetBlob {
                slot_id: atlas_slot,
                width: 256,
                height: 128,
                format: PixelFormat::R8,
                sha256: r8_hash,
            },
            SceneOp::SlotSetBlob {
                slot_id: color_slot,
                width: 128,
                height: 64,
                format: PixelFormat::Rgba8,
                sha256: rgba_twin_hash,
            },
            SceneOp::NodeSetGroup {
                node_id: 1,
                parent: None,
                order: 0,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                clip: None,
                opacity: 1.0,
                flags: 0,
            },
            SceneOp::NodeSetGlyphRun {
                node_id: 2,
                x: 24.5,
                y: 48.0,
                atlas_slot_id: atlas_slot,
                atlas_width: 256,
                atlas_height: 128,
                rgba: srgb_ink,
                glyphs: glyphs.clone(),
            },
            SceneOp::NodePlace {
                node_id: 2,
                parent: Some(1),
                order: 0,
            },
        ],
    )
    .expect("GlyphRun frame");

    assert_eq!(bridge.window_scene_counts(1), Some((2, 1)));
    let wire = recv_frame_wire(&rx);
    let slot_sets = collect_slot_sets(&wire);
    assert_eq!(slot_sets.len(), 2);
    let fslot_r8 = slot_sets[0].slot_id;
    let fslot_rgba = slot_sets[1].slot_id;
    assert_eq!(fslot_rgba, color_atlas_slot(fslot_r8));

    let glyph_nodes: Vec<GlyphRunParams> = wire
        .iter()
        .filter(|w| w.op == control::OP_SCENE_NODE_SET)
        .filter_map(|w| {
            let p: SceneNodeSetPayload = decode(&w.payload).ok()?;
            (p.op_id == scene_ops::ATRIUM_TEXT_GLYPH_RUN)
                .then(|| decode(&p.params).expect("decode GlyphRunParams"))
        })
        .collect();
    assert_eq!(glyph_nodes.len(), 1);
    let gp = &glyph_nodes[0];
    assert_eq!(gp.x, 24.5);
    assert_eq!(gp.y, 48.0);
    assert_eq!(gp.atlas_slot_id, fslot_r8);
    assert_eq!((gp.atlas_width, gp.atlas_height), (256, 128));
    let expected_lin = srgb_to_linear_rgba(srgb_ink);
    assert!(approx_eq(gp.r, expected_lin[0], 1e-6));
    assert!(approx_eq(gp.g, expected_lin[1], 1e-6));
    assert!(approx_eq(gp.b, expected_lin[2], 1e-6));
    assert!(approx_eq(gp.a, expected_lin[3], 1e-6));
    assert_eq!(gp.glyphs.len(), 2);
    assert_eq!(gp.glyphs[0].atlas_u, 4);
    assert_eq!(gp.glyphs[1].atlas_u, GLYPH_COLOR | 16);

    // Hostile / negative controls (must leave scene_v2 counts untouched and not leak frames):
    let mk_glyph_op = |slot: u32, aw: u32, ah: u32| SceneOp::NodeSetGlyphRun {
        node_id: 99,
        x: 0.0,
        y: 0.0,
        atlas_slot_id: slot,
        atlas_width: aw,
        atlas_height: ah,
        rgba: srgb_ink,
        glyphs: vec![glyphs[0]],
    };
    // Missing FEATURE_GLYPH_RUN
    assert!(send_frame_ops(
        &mut bridge,
        1,
        2,
        FEATURE_SCENE_V2,
        vec![],
        vec![mk_glyph_op(atlas_slot, 256, 128)]
    )
    .is_err());
    // Unbound slot
    assert!(send_frame_ops(
        &mut bridge,
        1,
        3,
        feats,
        vec![],
        vec![mk_glyph_op(999, 256, 128)]
    )
    .is_err());
    // RGBA8 slot instead of R8Unorm
    assert!(send_frame_ops(
        &mut bridge,
        1,
        4,
        feats,
        vec![],
        vec![mk_glyph_op(color_slot, 128, 64)]
    )
    .is_err());
    // Dimension mismatch
    assert!(send_frame_ops(
        &mut bridge,
        1,
        5,
        feats,
        vec![],
        vec![mk_glyph_op(atlas_slot, 128, 128)]
    )
    .is_err());
    assert_eq!(
        bridge.window_scene_counts(1),
        Some((2, 1)),
        "failed GlyphRun ops must not mutate scene_v2"
    );

    // NodeClear works on GlyphRun node and drops node count from 2 -> 1.
    send_frame_ops(
        &mut bridge,
        1,
        6,
        feats,
        vec![],
        vec![SceneOp::NodeClear { node_id: 2 }],
    )
    .expect("NodeClear GlyphRun");
    let _ = recv_frame_wire(&rx);
    assert_eq!(bridge.window_scene_counts(1), Some((1, 1)));

    drop(bridge);
    let _ = server_thread.join();
}

#[test]
fn node_set_texture_persp_translation_multiband_r8_rejection_and_validation_parity() {
    let (mut bridge, rx, _ev_tx, server_thread) = new_test_bridge(MockFrescodConfig::default());
    let feats = FEATURE_SCENE_V2 | FEATURE_TEXTURE_PERSP | FEATURE_GLYPH_RUN;

    let rgba = vec![0xCCu8; 64 * 64 * 4];
    let rgba_hash = sha256_bytes(&rgba);
    let r8 = vec![0x55u8; 32 * 32];
    let r8_hash = sha256_bytes(&r8);

    let homography = [160.0, 14.0, 20.0, -6.0, 110.0, 12.0, 0.2, -0.05, 1.0];
    let uv = [0.25, 0.125, 0.75, 0.875];
    let clip = Some([0.0, 0.0, 400.0, 300.0]);

    send_frame_ops(
        &mut bridge,
        1,
        1,
        feats,
        vec![rgba, r8],
        vec![
            SceneOp::SlotSetBlob {
                slot_id: 1,
                width: 64,
                height: 64,
                format: PixelFormat::Rgba8,
                sha256: rgba_hash,
            },
            SceneOp::SlotSetBlob {
                slot_id: 2,
                width: 32,
                height: 32,
                format: PixelFormat::R8,
                sha256: r8_hash,
            },
            SceneOp::NodeSetTexturePersp {
                node_id: 10,
                slot_id: 1,
                homography,
                uv_rect: uv,
                opacity: 0.9,
                clip,
            },
            SceneOp::NodePlace {
                node_id: 10,
                parent: None,
                order: 0,
            },
        ],
    )
    .expect("TexturePersp frame");

    assert_eq!(bridge.window_scene_counts(1), Some((1, 0)));
    let wire = recv_frame_wire(&rx);
    let slot_sets = collect_slot_sets(&wire);
    let rgba_fslot = slot_sets[0].slot_id;
    let persp_nodes: Vec<TexturePerspParams> = wire
        .iter()
        .filter(|w| w.op == control::OP_SCENE_NODE_SET)
        .filter_map(|w| {
            let p: SceneNodeSetPayload = decode(&w.payload).ok()?;
            (p.op_id == scene_ops::ATRIUM_CORE_TEXTURE_PERSP)
                .then(|| decode(&p.params).expect("decode TexturePerspParams"))
        })
        .collect();
    assert_eq!(persp_nodes.len(), 1);
    assert_eq!(
        persp_nodes[0],
        TexturePerspParams {
            slot_id: rgba_fslot,
            homography,
            uv_rect: uv,
            opacity: 0.9,
            clip,
        }
    );

    // Hostile / negative controls:
    // 1. Missing FEATURE_TEXTURE_PERSP
    assert!(send_frame_ops(
        &mut bridge,
        1,
        2,
        FEATURE_SCENE_V2,
        vec![],
        vec![SceneOp::NodeSetTexturePersp {
            node_id: 11,
            slot_id: 1,
            homography,
            uv_rect: uv,
            opacity: 1.0,
            clip: None,
        }]
    )
    .is_err());
    // 2. Unbound slot
    assert!(send_frame_ops(
        &mut bridge,
        1,
        3,
        feats,
        vec![],
        vec![SceneOp::NodeSetTexturePersp {
            node_id: 11,
            slot_id: 999,
            homography,
            uv_rect: uv,
            opacity: 1.0,
            clip: None,
        }]
    )
    .is_err());
    // 3. R8Unorm slot rejected on BOTH NodeSetTexturePersp and NodeSetTextureXf!
    assert!(send_frame_ops(
        &mut bridge,
        1,
        4,
        feats,
        vec![],
        vec![SceneOp::NodeSetTexturePersp {
            node_id: 11,
            slot_id: 2,
            homography,
            uv_rect: uv,
            opacity: 1.0,
            clip: None,
        }]
    )
    .is_err());
    assert!(send_frame_ops(
        &mut bridge,
        1,
        5,
        feats,
        vec![],
        vec![SceneOp::NodeSetTextureXf {
            node_id: 11,
            slot_id: 2,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            w: 32.0,
            h: 32.0,
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            opacity: 1.0,
            clip: None,
        }]
    )
    .is_err());
    assert_eq!(bridge.window_scene_counts(1), Some((1, 0)));

    // Multi-band tiled RGBA8 slot (2048 x 2100 -> 2 bands: rows 0..2047, 2047..2100):
    // Band-contained UV remaps cleanly; band-straddling UV fails closed.
    let mb_rgba = vec![0x33u8; 2048 * 2100 * 4];
    bridge
        .upload_rgba_surface(1, 3, 2048, 2100, mb_rgba, None)
        .expect("multi-band upload");
    let mb_sets = collect_slot_sets(&recv_until_op(&rx, &[control::OP_SCENE_FRAME_END]));
    assert_eq!(mb_sets.len(), 2);
    let band0_fslot = mb_sets[0].slot_id;

    // Band-contained UV [0.0, 0.0, 1.0, 0.5] lies strictly inside band 0.
    send_frame_ops(
        &mut bridge,
        1,
        6,
        feats,
        vec![],
        vec![SceneOp::NodeSetTexturePersp {
            node_id: 12,
            slot_id: 3,
            homography,
            uv_rect: [0.0, 0.0, 1.0, 0.5],
            opacity: 1.0,
            clip: None,
        }],
    )
    .expect("band-contained TexturePersp");
    let wire_mb = recv_frame_wire(&rx);
    let mb_persp: Vec<TexturePerspParams> = wire_mb
        .iter()
        .filter(|w| w.op == control::OP_SCENE_NODE_SET)
        .filter_map(|w| {
            let p: SceneNodeSetPayload = decode(&w.payload).ok()?;
            (p.op_id == scene_ops::ATRIUM_CORE_TEXTURE_PERSP)
                .then(|| decode(&p.params).expect("decode TexturePerspParams"))
        })
        .collect();
    assert_eq!(mb_persp.len(), 1);
    assert_eq!(mb_persp[0].slot_id, band0_fslot);
    assert!(mb_persp[0].uv_rect[3] > 0.5, "band-0 v1 must be remapped to band height");

    // Band-straddling UV [0.0, 0.0, 1.0, 1.0] spans both bands -> rejected!
    assert!(send_frame_ops(
        &mut bridge,
        1,
        7,
        feats,
        vec![],
        vec![SceneOp::NodeSetTexturePersp {
            node_id: 13,
            slot_id: 3,
            homography,
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            opacity: 1.0,
            clip: None,
        }]
    )
    .is_err());

    // Exact wire-vs-fresco_protocol TexturePerspParams::validate() parity corpus!
    let parity_cases: &[([f32; 9], [f32; 4], f32, Option<[f32; 4]>)] = &[
        // Valid cases (boundaries included)
        ([100.0, 0.0, 0.0, 0.0, 100.0, 0.0, 0.0, 0.0, 1.0], [0.0, 0.0, 1.0, 1.0], 1.0, None),
        (homography, uv, 0.75, clip),
        ([-100.0, 0.0, 100.0, 0.0, 50.0, 0.0, 0.0, 0.0, 1.0], [0.5, 0.0, 0.5, 1.0], 0.0, Some([0.0, 0.0, 0.0, 10.0])),
        ([10.0, 0.0, 0.0, 0.0, 10.0, 0.0, 0.0, 0.0, 1e-3_f32], [0.0, 0.0, 1.0, 1.0], 1.0, None),
        (
            [MAX_TEXTURE_PERSP_HOMOG_XY, 0.0, 0.0, 0.0, MAX_TEXTURE_PERSP_HOMOG_XY, 0.0, 0.0, 0.0, MAX_TEXTURE_PERSP_PROJ],
            [0.0, 0.0, 1.0, 1.0],
            1.0,
            None,
        ),
        // Invalid cases (exact boundaries & hostile values)
        ([10.0, 0.0, 0.0, 0.0, 10.0, 0.0, 0.0, 0.0, 0.0009999999_f32], [0.0, 0.0, 1.0, 1.0], 1.0, None),
        ([100.0, 0.0, 0.0, 0.0, 100.0, 0.0, 0.0, 0.0, 64.5], [0.0, 0.0, 1.0, 1.0], 1.0, None),
        ([MAX_TEXTURE_PERSP_HOMOG_XY + 1.0, 0.0, 0.0, 0.0, 100.0, 0.0, 0.0, 0.0, 64.0], [0.0, 0.0, 1.0, 1.0], 1.0, None),
        ([1.0 / 128.0, 0.0, 0.0, 0.0, 1.0 / 128.0, 0.0, 0.0, 0.0, 1.0], [0.0, 0.0, 1.0, 1.0], 1.0, None),
        ([100.0, 0.0, 0.0, 0.0, 100.0, 0.0, -0.6, -0.6, 1.0], [0.0, 0.0, 1.0, 1.0], 1.0, None),
        ([10.0, 0.0, 400.0, 0.0, 10.0, 0.0, 0.0, 0.0, 0.01], [0.0, 0.0, 1.0, 1.0], 1.0, None),
        ([100.0, 0.0, 0.0, 0.0, 100.0, 0.0, 0.0, 0.0, 1.0], [0.7, 0.0, 0.2, 1.0], 1.0, None),
        ([100.0, 0.0, 0.0, 0.0, 100.0, 0.0, 0.0, 0.0, 1.0], [0.0, 0.0, 1.0, 1.0], 1.01, None),
        ([100.0, 0.0, 0.0, 0.0, 100.0, 0.0, 0.0, 0.0, 1.0], [0.0, 0.0, 1.0, 1.0], 1.0, Some([10.0, 0.0, 5.0, 10.0])),
        ([f32::NAN, 0.0, 0.0, 0.0, 100.0, 0.0, 0.0, 0.0, 1.0], [0.0, 0.0, 1.0, 1.0], 1.0, None),
    ];
    for (idx, &(h, uvr, op, cl)) in parity_cases.iter().enumerate() {
        let wire_ok = SceneOp::NodeSetTexturePersp {
            node_id: 1,
            slot_id: 1,
            homography: h,
            uv_rect: uvr,
            opacity: op,
            clip: cl,
        }
        .validate()
        .is_ok();
        let fresco_ok = TexturePerspParams {
            slot_id: 1,
            homography: h,
            uv_rect: uvr,
            opacity: op,
            clip: cl,
        }
        .validate()
        .is_ok();
        assert_eq!(
            wire_ok, fresco_ok,
            "wire vs fresco_protocol TexturePerspParams::validate() mismatch on case {idx}"
        );
    }

    drop(bridge);
    let _ = server_thread.join();
}




