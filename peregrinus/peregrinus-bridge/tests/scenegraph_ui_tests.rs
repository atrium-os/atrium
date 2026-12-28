//! End-to-end Atrium Scenegraph UI integration tests (Feature F10a).
//!
//! Exercises all 6 Atrium Scene v2 UI acceptance scenes over real `UnixStream::pair()`
//! sockets through `FrescoBridge` into a zero-`unsafe`, deadlock-free mock `frescod`:
//!   1. Rounded buttons (Atrium Light, `radius::SM = 6.0`, `<= 1` `accent_fill` CTA)
//!   2. Keyboard-only focus ring (`Focus.cause == POINTER` suppressed vs `KEYBOARD` drawn beneath body)
//!   3. Textbox + `1.5px` `accent_fg` caret + `FONT_OPEN` / `TEXT_MEASURE` / `TEXT_RUN`
//!   4. Live Light -> Dark `EV_APPEARANCE_CHANGED` re-theming
//!   5. Anchored popup menu (`POPUP_OPEN`/`POPUP_PLACE`/`POPUP_CLOSE`, `EV_POPUP_PLACED`/`EV_POPUP_DISMISSED`, HiDPI 2.0x, `default_window` preservation)
//!   6. Hybrid native vector + `NODE_SET_TEXTURE_XF` UV-slice fallback at exact Z order
//!
//! Plus full 6-scene session, `serve_fen1_stream_v2` single-pass showcase, and
//! exhaustive 256-byte IEC 61966-2-1 sRGB -> linear parity against `pergola`.

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use aqueduct::{classes::CLASS_DISPLAY, flag, Connection as AqConn, MAX_PAYLOAD};
use fresco_client::Connection as FrescoConn;
use fresco_protocol::{
    control, decode, encode, scene_ops, AppearancePayload, FontClosePayload, FontOpenPayload,
    FontOpenResponse, GroupParams, PlaceParams, PopupCreatePayload, PopupDismissedEvent,
    PopupPlacePayload, PopupPlacedEvent, RectParams, SceneNodeSetPayload, SlotSetPayload,
    TextMeasurePayload, TextMeasureResponse, TextRunInstallPayload, TextureXfParams,
    WindowCreateReply, WindowDestroyPayload, WindowFocusChangedEvent, WindowPresentDamagePayload,
    WindowPresentPayload,
};
use peregrinus_bridge::mock_guest::{
    run_scenegraph_ui_mock_guest, run_scenegraph_ui_single_pass_showcase, AtriumSrgbTokens,
    ScenegraphUiFrame, SCENEGRAPH_UI_FEATURES, SCENEGRAPH_UI_MAIN_WINDOW,
    SCENEGRAPH_UI_POPUP_WINDOW,
};
use peregrinus_bridge::scene_v2::{
    srgb_byte_to_linear, srgb_rgba_to_f32, srgb_to_linear_rgba,
};
use peregrinus_bridge::{
    run_mock_guest_on_stream, BridgeError, FrescoBridge, FrescoBridgeConfig, MockGuestScenario,
    SliceGuestMemory,
};
use peregrinus_wire::{
    appearance_scheme, focus_cause, popup_align, popup_dismiss, popup_side, Ack, FontOpen,
    GuestMessage, HostMessage, InputEvent, PixelFormat, PopupEvent, PopupOpen, PopupPlace,
    RecordDecoder, TextMeasure, WindowHeader,
};

const CHANNEL_TIMEOUT: Duration = Duration::from_secs(5);
const PUMP_DEADLINE: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
struct RecordedWire {
    op: u16,
    flags: u16,
    payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
struct PresentNotice {
    window_id: u32,
    seq: usize,
}

#[derive(Debug, Clone, Copy)]
struct PopupPlaceNotice {
    window_id: u32,
}

#[derive(Debug, Clone)]
struct MockFrescodUiConfig {
    scale_milli: u32,
    initial_appearance: AppearancePayload,
}

impl Default for MockFrescodUiConfig {
    fn default() -> Self {
        Self {
            scale_milli: 1000,
            initial_appearance: AppearancePayload {
                scheme: appearance_scheme::LIGHT,
                high_contrast: false,
                accent: 0,
                text_size_milli: 1000,
            },
        }
    }
}

struct MockFrescodUi {
    wire_rx: mpsc::Receiver<RecordedWire>,
    present_rx: mpsc::Receiver<PresentNotice>,
    popup_place_rx: mpsc::Receiver<PopupPlaceNotice>,
    ev_tx: mpsc::Sender<Vec<(u16, Vec<u8>)>>,
    handle: thread::JoinHandle<()>,
}

fn spawn_mock_frescod_ui(stream: UnixStream, cfg: MockFrescodUiConfig) -> MockFrescodUi {
    stream
        .set_read_timeout(Some(Duration::from_millis(10)))
        .expect("mock frescod read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("mock frescod write timeout");

    let (wire_tx, wire_rx) = mpsc::channel();
    let (present_tx, present_rx) = mpsc::channel();
    let (popup_place_tx, popup_place_rx) = mpsc::channel();
    let (ev_tx, ev_rx) = mpsc::channel::<Vec<(u16, Vec<u8>)>>();

    let handle = thread::spawn(move || {
        let mut conn = AqConn::wrap(stream).expect("mock frescod AqConn::wrap");
        conn.set_cache_cap(64 * 1024 * 1024);
        let mut next_win = 10u32;
        let mut next_font = 100u32;
        let mut font_by_name: HashMap<String, u32> = HashMap::new();
        let mut present_seq = 0usize;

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
                        "Aqueduct payload {} > MAX_PAYLOAD",
                        msg.payload.len()
                    );
                    let _ = wire_tx.send(RecordedWire {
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
                            let req: PopupPlacePayload =
                                decode(&msg.payload).expect("decode PopupPlacePayload");
                            let _ =
                                conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &[]);
                            let _ = popup_place_tx.send(PopupPlaceNotice {
                                window_id: req.window_id,
                            });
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
                            let font_id = *font_by_name.entry(req.name.clone()).or_insert_with(|| {
                                let id = next_font;
                                next_font += 1;
                                id
                            });
                            let resp = FontOpenResponse {
                                font_id,
                                units_per_em: 1000,
                                ascent_units: 800,
                                descent_units: -200,
                                mono_advance_units: if req.name.contains("mono") { 600 } else { 0 },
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
                        control::OP_WINDOW_PRESENT => {
                            let p: WindowPresentPayload =
                                decode(&msg.payload).expect("decode WindowPresentPayload");
                            present_seq += 1;
                            let _ = present_tx.send(PresentNotice {
                                window_id: p.window_id,
                                seq: present_seq,
                            });
                        }
                        control::OP_WINDOW_PRESENT_DAMAGE => {
                            let p: WindowPresentDamagePayload =
                                decode(&msg.payload).expect("decode WindowPresentDamagePayload");
                            present_seq += 1;
                            let _ = present_tx.send(PresentNotice {
                                window_id: p.window_id,
                                seq: present_seq,
                            });
                        }
                        control::OP_SLOT_SET_SHM => {
                            let _ = conn.take_fds(1);
                        }
                        _ => {}
                    }
                }
                Err(e)
                    if e.kind() == ErrorKind::TimedOut || e.kind() == ErrorKind::WouldBlock =>
                {
                    continue;
                }
                Err(_) => break,
            }
        }
    });

    MockFrescodUi {
        wire_rx,
        present_rx,
        popup_place_rx,
        ev_tx,
        handle,
    }
}

/// Zero-`unsafe`, deadlock-free reactive bridge driver: keeps `host_sock` in
/// blocking mode with a 10ms read timeout so `poll_fresco_events` drains async
/// `frescod` events promptly between guest reads without spurious write `WouldBlock`.
fn pump_bridge_v2(
    bridge: &mut FrescoBridge,
    mut host_sock: UnixStream,
) -> Result<(), BridgeError> {
    host_sock.set_read_timeout(Some(Duration::from_millis(10)))?;
    host_sock.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut host_writer = host_sock.try_clone()?;
    let mem = SliceGuestMemory::default();
    let deadline = Instant::now() + PUMP_DEADLINE;

    // Read the 16-byte FEN1 WindowHeader using bounded 10ms slices.
    let mut hdr_bytes = [0u8; 16];
    let mut hdr_pos = 0usize;
    while hdr_pos < hdr_bytes.len() {
        if Instant::now() >= deadline {
            return Err(BridgeError::Execution(
                "pump_bridge_v2 timed out waiting for WindowHeader".into(),
            ));
        }
        match host_sock.read(&mut hdr_bytes[hdr_pos..]) {
            Ok(0) => {
                return Err(BridgeError::Execution(
                    "EOF before complete WindowHeader".into(),
                ))
            }
            Ok(n) => hdr_pos += n,
            Err(e)
                if e.kind() == ErrorKind::WouldBlock
                    || e.kind() == ErrorKind::TimedOut
                    || e.kind() == ErrorKind::Interrupted =>
            {
                continue;
            }
            Err(e) => return Err(e.into()),
        }
    }
    let mut hdr_cur = std::io::Cursor::new(hdr_bytes);
    let _hdr = WindowHeader::read_from(&mut hdr_cur)?;

    // Push initial TAG_APPEARANCE (0x84) carrying host_features.
    bridge.push_initial_appearance(&mut host_writer)?;

    let mut decoder = RecordDecoder::new();
    let mut buf = [0u8; 4096];

    loop {
        if Instant::now() >= deadline {
            return Err(BridgeError::Execution(
                "pump_bridge_v2 hit overall deadline".into(),
            ));
        }

        bridge.poll_fresco_events(&mut host_writer, Instant::now())?;

        match host_sock.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let records = decoder.push(&buf[..n])?;
                for rec in records {
                    let msg = GuestMessage::decode_record(rec)?;
                    let is_close = matches!(msg, GuestMessage::WindowClose { .. });
                    bridge.handle_guest_message(msg, &mem, Some(&mut host_writer), Instant::now())?;
                    bridge.poll_fresco_events(&mut host_writer, Instant::now())?;
                    if is_close
                        && bridge.fresco_window_id(SCENEGRAPH_UI_MAIN_WINDOW).is_none()
                        && bridge.popup_count() == 0
                    {
                        return Ok(());
                    }
                }
            }
            Err(e)
                if e.kind() == ErrorKind::WouldBlock
                    || e.kind() == ErrorKind::TimedOut
                    || e.kind() == ErrorKind::Interrupted =>
            {
                continue;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

type BridgeAndFrescodHandle = (
    UnixStream,
    MockFrescodUi,
    thread::JoinHandle<(Result<(), BridgeError>, usize, usize)>,
);

fn spawn_bridge_and_frescod(cfg: MockFrescodUiConfig) -> BridgeAndFrescodHandle {
    let (client_s, server_s) = UnixStream::pair().expect("fresco UnixStream::pair");
    client_s
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("fresco client read timeout");
    client_s
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("fresco client write timeout");

    let mock_frescod = spawn_mock_frescod_ui(server_s, cfg);
    let fresco = FrescoConn::wrap(client_s).expect("FrescoConn::wrap");

    let (guest_sock, host_sock) = UnixStream::pair().expect("fen1 UnixStream::pair");
    let bridge_handle = thread::spawn(move || {
        let mut bridge = FrescoBridge::new(fresco, FrescoBridgeConfig::default());
        let res = pump_bridge_v2(&mut bridge, host_sock);
        let open_fonts = bridge.open_font_count();
        let open_popups = bridge.popup_count();
        drop(bridge);
        (res, open_fonts, open_popups)
    });

    (guest_sock, mock_frescod, bridge_handle)
}

fn drain_recorded(rx: &mpsc::Receiver<RecordedWire>) -> Vec<RecordedWire> {
    let mut out = Vec::new();
    while let Ok(m) = rx.try_recv() {
        out.push(m);
    }
    out
}

/// Partition recorded Fresco wire ops into contiguous slices ending at each
/// `OP_WINDOW_PRESENT` (or `OP_WINDOW_PRESENT_DAMAGE`).
fn split_frames_by_present(ops: &[RecordedWire]) -> Vec<(u32, &[RecordedWire])> {
    let mut frames = Vec::new();
    let mut start = 0usize;
    for (idx, msg) in ops.iter().enumerate() {
        if msg.op == control::OP_WINDOW_PRESENT {
            let p: WindowPresentPayload =
                decode(&msg.payload).expect("decode WindowPresentPayload");
            frames.push((p.window_id, &ops[start..=idx]));
            start = idx + 1;
        } else if msg.op == control::OP_WINDOW_PRESENT_DAMAGE {
            let p: WindowPresentDamagePayload =
                decode(&msg.payload).expect("decode WindowPresentDamagePayload");
            frames.push((p.window_id, &ops[start..=idx]));
            start = idx + 1;
        }
    }
    frames
}

fn approx_eq(a: f32, b: f32, eps: f32) -> bool {
    (a - b).abs() <= eps
}

fn rgba_approx_eq(r: f32, g: f32, b: f32, a: f32, expected: [f32; 4]) -> bool {
    approx_eq(r, expected[0], 1e-6)
        && approx_eq(g, expected[1], 1e-6)
        && approx_eq(b, expected[2], 1e-6)
        && approx_eq(a, expected[3], 1e-6)
}

fn assert_not_tech_blue(r: f32, g: f32, b: f32, label: &str) {
    let win_blue_lin = srgb_to_linear_rgba([0x00, 0x78, 0xD7, 0xFF]);
    let dist_lin = (r - win_blue_lin[0])
        .abs()
        .max((g - win_blue_lin[1]).abs())
        .max((b - win_blue_lin[2]).abs());
    assert!(
        dist_lin > 0.05,
        "{label}: emitted color ({r}, {g}, {b}) matches forbidden #0078D7 tech-blue"
    );
    let dist_srgb = (r - 0.0)
        .abs()
        .max((g - (0x78 as f32 / 255.0)).abs())
        .max((b - (0xD7 as f32 / 255.0)).abs());
    assert!(
        dist_srgb > 0.05,
        "{label}: emitted color ({r}, {g}, {b}) matches unlinearized #0078D7 tech-blue"
    );
}

struct DecodedFrame {
    window_id: u32,
    groups: Vec<(u32, GroupParams)>,
    rects: Vec<(u32, RectParams)>,
    places: Vec<(u32, PlaceParams)>,
    texture_xfs: Vec<(u32, TextureXfParams)>,
    text_runs: Vec<TextRunInstallPayload>,
    slot_sets: Vec<SlotSetPayload>,
}

/// Validate frame-level invariants (single frame bracket, Aqueduct `flags` ==
/// target window ID, zero stray `ATRIUM_CORE_TEXTURE`, `<= 1` `accent_fill` CTA,
/// zero `#0078D7` tech-blue) and decode all scene payloads.
fn decode_and_verify_frame(
    frame_label: &str,
    expected_window: u32,
    slice: &[RecordedWire],
) -> DecodedFrame {
    let begin_pos: Vec<usize> = slice
        .iter()
        .enumerate()
        .filter_map(|(i, m)| (m.op == control::OP_SCENE_FRAME_BEGIN).then_some(i))
        .collect();
    let end_pos: Vec<usize> = slice
        .iter()
        .enumerate()
        .filter_map(|(i, m)| (m.op == control::OP_SCENE_FRAME_END).then_some(i))
        .collect();
    let present_pos: Vec<usize> = slice
        .iter()
        .enumerate()
        .filter_map(|(i, m)| {
            (m.op == control::OP_WINDOW_PRESENT || m.op == control::OP_WINDOW_PRESENT_DAMAGE)
                .then_some(i)
        })
        .collect();

    assert_eq!(
        begin_pos.len(),
        1,
        "{frame_label}: expected single OP_SCENE_FRAME_BEGIN, got {}",
        begin_pos.len()
    );
    assert_eq!(
        end_pos.len(),
        1,
        "{frame_label}: expected single OP_SCENE_FRAME_END, got {}",
        end_pos.len()
    );
    assert_eq!(
        present_pos.len(),
        1,
        "{frame_label}: expected single OP_WINDOW_PRESENT, got {}",
        present_pos.len()
    );
    assert!(
        begin_pos[0] < end_pos[0] && end_pos[0] < present_pos[0],
        "{frame_label}: bad bracket ordering begin={begin_pos:?} end={end_pos:?} present={present_pos:?}"
    );

    let expected_flags = u16::try_from(expected_window).expect("window_id fits u16");
    let mut groups = Vec::new();
    let mut rects = Vec::new();
    let mut places = Vec::new();
    let mut texture_xfs = Vec::new();
    let mut text_runs = Vec::new();
    let mut slot_sets = Vec::new();

    for m in slice {
        if m.op == control::OP_SCENE_FRAME_BEGIN
            || m.op == control::OP_SCENE_FRAME_END
            || m.op == control::OP_SCENE_NODE_SET
            || m.op == control::OP_SCENE_NODE_CLEAR
            || m.op == control::OP_TEXT_RUN_INSTALL
        {
            assert_eq!(
                m.flags, expected_flags,
                "{frame_label}: op 0x{:04x} routed to flags={}, expected window {expected_flags}",
                m.op, m.flags
            );
        }

        match m.op {
            control::OP_SCENE_NODE_SET => {
                let ns: SceneNodeSetPayload = decode(&m.payload).expect("SceneNodeSetPayload");
                assert_ne!(
                    ns.op_id,
                    scene_ops::ATRIUM_CORE_TEXTURE,
                    "{frame_label}: FEATURE_SCENE_V2 must not emit stray ATRIUM_CORE_TEXTURE"
                );
                match ns.op_id {
                    scene_ops::ATRIUM_CORE_GROUP => {
                        let gp: GroupParams = decode(&ns.params).expect("GroupParams");
                        groups.push((ns.node_id, gp));
                    }
                    scene_ops::ATRIUM_CORE_RECT => {
                        let rp: RectParams = decode(&ns.params).expect("RectParams");
                        assert_not_tech_blue(rp.r, rp.g, rp.b, frame_label);
                        rects.push((ns.node_id, rp));
                    }
                    scene_ops::ATRIUM_CORE_PLACE => {
                        let pp: PlaceParams = decode(&ns.params).expect("PlaceParams");
                        places.push((ns.node_id, pp));
                    }
                    scene_ops::ATRIUM_CORE_TEXTURE_XF => {
                        let tp: TextureXfParams = decode(&ns.params).expect("TextureXfParams");
                        texture_xfs.push((ns.node_id, tp));
                    }
                    _ => {}
                }
            }
            control::OP_TEXT_RUN_INSTALL => {
                let tr: TextRunInstallPayload = decode(&m.payload).expect("TextRunInstallPayload");
                assert_not_tech_blue(tr.r, tr.g, tr.b, frame_label);
                text_runs.push(tr);
            }
            control::OP_SLOT_SET => {
                let ss: SlotSetPayload = decode(&m.payload).expect("SlotSetPayload");
                slot_sets.push(ss);
            }
            _ => {}
        }
    }

    // §17 restraint: strictly <= 1 solid accent_fill CTA per window per frame.
    let accent_fill_lin = srgb_to_linear_rgba(AtriumSrgbTokens::LIGHT.accent_fill);
    let cta_count = rects
        .iter()
        .filter(|(_, r)| rgba_approx_eq(r.r, r.g, r.b, r.a, accent_fill_lin))
        .count();
    assert!(
        cta_count <= 1,
        "{frame_label}: violated §17 restraint (found {cta_count} accent_fill CTAs, max 1)"
    );

    DecodedFrame {
        window_id: expected_window,
        groups,
        rects,
        places,
        texture_xfs,
        text_runs,
        slot_sets,
    }
}

fn guest_handshake_and_font(stream: &mut UnixStream) -> (peregrinus_wire::Appearance, u32, peregrinus_wire::TextMeasureReply) {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("guest read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("guest write timeout");
    WindowHeader {
        window: SCENEGRAPH_UI_MAIN_WINDOW,
        epoch: 1,
    }
    .write_to(stream)
    .expect("WindowHeader");
    stream.flush().expect("flush header");

    let ap = match HostMessage::read_from(stream).expect("read initial appearance") {
        Some(HostMessage::Appearance(ap)) => ap,
        other => panic!("expected initial Appearance, got {other:?}"),
    };
    GuestMessage::FontOpen(FontOpen {
        req_id: 1,
        name: "system-sans".to_owned(),
    })
    .write_to(stream)
    .expect("FontOpen");
    stream.flush().expect("flush FontOpen");
    let font_id = match HostMessage::read_from(stream).expect("read FontReply") {
        Some(HostMessage::FontReply(r)) => {
            assert_eq!(r.req_id, 1);
            assert_ne!(r.font_id, 0);
            r.font_id
        }
        other => panic!("expected FontReply, got {other:?}"),
    };
    GuestMessage::TextMeasure(TextMeasure {
        req_id: 2,
        font_id,
        size_px: 15.0,
        weight: 400,
        text: "Hello Atrium".to_owned(),
    })
    .write_to(stream)
    .expect("TextMeasure");
    stream.flush().expect("flush TextMeasure");
    let tmr = match HostMessage::read_from(stream).expect("read TextMeasureReply") {
        Some(HostMessage::TextMeasureReply(r)) => {
            assert_eq!(r.req_id, 2);
            assert!(r.width_px > 0.0);
            r
        }
        other => panic!("expected TextMeasureReply, got {other:?}"),
    };
    (ap, font_id, tmr)
}

fn guest_read_ack(stream: &mut UnixStream, win: u32, ver: u64) {
    match HostMessage::read_from(stream).expect("read Ack") {
        Some(HostMessage::Ack(Ack::Holds {
            window,
            epoch: 1,
            version,
        })) if window == win && version == ver => {}
        other => panic!("expected Ack(win={win}, v={ver}), got {other:?}"),
    }
}

fn guest_shutdown(stream: &mut UnixStream, font_id: u32) {
    GuestMessage::FontClose { font_id }
        .write_to(stream)
        .expect("FontClose");
    GuestMessage::WindowClose {
        window: SCENEGRAPH_UI_MAIN_WINDOW,
    }
    .write_to(stream)
    .expect("WindowClose");
    stream.flush().expect("flush shutdown");
}

// ---------------------------------------------------------------------------
// 1. Scene 1 — Rounded Buttons (Atrium Light, radius::SM = 6.0, <= 1 CTA)
// ---------------------------------------------------------------------------

#[test]
fn scene_1_rounded_buttons_atrium_light() {
    let (mut guest_sock, frescod, bridge_handle) =
        spawn_bridge_and_frescod(MockFrescodUiConfig::default());

    let guest_thread = thread::spawn(move || {
        let (ap, font_id, _tmr) = guest_handshake_and_font(&mut guest_sock);
        assert_eq!(ap.scheme, appearance_scheme::LIGHT);
        assert_eq!(
            ap.host_features & SCENEGRAPH_UI_FEATURES,
            SCENEGRAPH_UI_FEATURES
        );
        let tok = AtriumSrgbTokens::for_scheme(ap.scheme);

        let mut f1 =
            ScenegraphUiFrame::new(1, 1, 0, 1, 640, 480, SCENEGRAPH_UI_FEATURES);
        f1.group(10, None, 0, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], None, 1.0, 0);
        f1.rect_rounded(11, Some(10), 0, 0.0, 0.0, 640.0, 480.0, 0.0, tok.bg_canvas);
        // Primary CTA button (radius::SM = 6.0, accent_fill + text_on_accent)
        f1.rect_rounded(24, Some(10), 1, 24.0, 24.0, 120.0, 32.0, 6.0, tok.accent_fill);
        f1.text_run(25, Some(10), 2, font_id, 15.0, 500, 56.0, 32.0, tok.text_on_accent, "Apply");
        // Secondary button (radius::SM = 6.0, border_strong + bg_elevated + text_primary)
        f1.bordered_rect_rounded(
            27,
            28,
            Some(10),
            3,
            4,
            156.0,
            24.0,
            120.0,
            32.0,
            6.0,
            tok.border_strong,
            tok.bg_elevated,
        );
        f1.text_run(29, Some(10), 5, font_id, 15.0, 500, 188.0, 32.0, tok.text_primary, "Cancel");
        f1.write_to(&mut guest_sock).expect("write Scene 1");
        guest_read_ack(&mut guest_sock, 1, 1);
        guest_shutdown(&mut guest_sock, font_id);
    });

    let p1 = frescod
        .present_rx
        .recv_timeout(CHANNEL_TIMEOUT)
        .expect("Scene 1 present");
    assert_eq!(p1.window_id, 10);

    guest_thread.join().expect("guest join");
    let (bridge_res, open_fonts, open_popups) = bridge_handle.join().expect("bridge join");
    bridge_res.expect("bridge ok");
    assert_eq!(open_fonts, 0);
    assert_eq!(open_popups, 0);
    frescod.handle.join().expect("frescod join");

    let ops = drain_recorded(&frescod.wire_rx);
    let frames = split_frames_by_present(&ops);
    assert_eq!(frames.len(), 1);
    let f1 = decode_and_verify_frame("Scene 1", 10, frames[0].1);

    let tok = AtriumSrgbTokens::LIGHT;
    let lin_accent = srgb_to_linear_rgba(tok.accent_fill);
    let lin_border = srgb_to_linear_rgba(tok.border_strong);
    let lin_elev = srgb_to_linear_rgba(tok.bg_elevated);
    let lin_on_accent = srgb_to_linear_rgba(tok.text_on_accent);
    let lin_text = srgb_to_linear_rgba(tok.text_primary);
    let lin_focus = srgb_to_linear_rgba(tok.focus_ring);

    // Primary CTA rect: radius 6.0, 120x32, linear accent_fill
    assert!(
        f1.rects.iter().any(|(_, r)| {
            approx_eq(r.radius, 6.0, 1e-6)
                && approx_eq(r.w, 120.0, 1e-6)
                && approx_eq(r.h, 32.0, 1e-6)
                && rgba_approx_eq(r.r, r.g, r.b, r.a, lin_accent)
        }),
        "Scene 1 missing rounded primary CTA rect"
    );
    // Secondary button: border_strong (radius 6.0) + bg_elevated inset (radius 5.0)
    assert!(
        f1.rects.iter().any(|(_, r)| {
            approx_eq(r.radius, 6.0, 1e-6) && rgba_approx_eq(r.r, r.g, r.b, r.a, lin_border)
        }),
        "Scene 1 missing secondary border_strong rect"
    );
    assert!(
        f1.rects.iter().any(|(_, r)| {
            approx_eq(r.radius, 5.0, 1e-6) && rgba_approx_eq(r.r, r.g, r.b, r.a, lin_elev)
        }),
        "Scene 1 missing secondary bg_elevated inset rect"
    );
    // No focus ring drawn before keyboard focus.
    assert!(
        !f1.rects
            .iter()
            .any(|(_, r)| rgba_approx_eq(r.r, r.g, r.b, r.a, lin_focus)),
        "Scene 1 must not emit focus_ring without keyboard focus"
    );
    // Text runs: Apply (text_on_accent) & Cancel (text_primary), weight 500.
    assert!(
        f1.text_runs.iter().any(|t| {
            t.text == "Apply"
                && t.weight == 500
                && rgba_approx_eq(t.r, t.g, t.b, t.a, lin_on_accent)
        }),
        "Scene 1 missing primary CTA label"
    );
    assert!(
        f1.text_runs.iter().any(|t| {
            t.text == "Cancel"
                && t.weight == 500
                && rgba_approx_eq(t.r, t.g, t.b, t.a, lin_text)
        }),
        "Scene 1 missing secondary button label"
    );
}

// ---------------------------------------------------------------------------
// 2. Scene 2 — Keyboard-Only Focus Ring (Pointer suppressed vs Keyboard ring)
// ---------------------------------------------------------------------------

#[test]
fn scene_2_keyboard_only_focus_ring() {
    let (mut guest_sock, frescod, bridge_handle) =
        spawn_bridge_and_frescod(MockFrescodUiConfig::default());

    let guest_thread = thread::spawn(move || {
        let (ap, font_id, _tmr) = guest_handshake_and_font(&mut guest_sock);
        let tok = AtriumSrgbTokens::for_scheme(ap.scheme);

        // Initial frame v=1 so window 10 exists.
        let mut f1 = ScenegraphUiFrame::new(1, 1, 0, 1, 640, 480, SCENEGRAPH_UI_FEATURES);
        f1.group(21, None, 0, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], None, 1.0, 0);
        f1.rect_rounded(24, Some(21), 2, 24.0, 24.0, 120.0, 32.0, 6.0, tok.accent_fill);
        f1.write_to(&mut guest_sock).expect("write v=1");
        guest_read_ack(&mut guest_sock, 1, 1);

        // Await POINTER focus -> emit button WITHOUT focus ring.
        match HostMessage::read_from(&mut guest_sock).expect("read pointer focus") {
            Some(HostMessage::Input(InputEvent::Focus {
                window: 1,
                focused: true,
                cause,
            })) => assert_eq!(cause, focus_cause::POINTER),
            other => panic!("expected Pointer Focus, got {other:?}"),
        }
        let mut f2 = ScenegraphUiFrame::new(1, 1, 1, 2, 640, 480, SCENEGRAPH_UI_FEATURES);
        f2.group(21, None, 0, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], None, 1.0, 0);
        f2.rect_rounded(24, Some(21), 2, 24.0, 24.0, 120.0, 32.0, 6.0, tok.accent_fill);
        f2.write_to(&mut guest_sock).expect("write v=2");
        guest_read_ack(&mut guest_sock, 1, 2);

        // Await KEYBOARD focus -> emit outer +3px halo (order 0) + inner +1px ring (order 1) BEFORE body (order 2).
        match HostMessage::read_from(&mut guest_sock).expect("read keyboard focus") {
            Some(HostMessage::Input(InputEvent::Focus {
                window: 1,
                focused: true,
                cause,
            })) => assert_eq!(cause, focus_cause::KEYBOARD),
            other => panic!("expected Keyboard Focus, got {other:?}"),
        }
        let mut f3 = ScenegraphUiFrame::new(1, 1, 2, 3, 640, 480, SCENEGRAPH_UI_FEATURES);
        f3.group(21, None, 0, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], None, 1.0, 0);
        f3.focus_ring(22, 23, Some(21), 0, 1, 24.0, 24.0, 120.0, 32.0, 6.0, &tok);
        f3.rect_rounded(24, Some(21), 2, 24.0, 24.0, 120.0, 32.0, 6.0, tok.accent_fill);
        f3.write_to(&mut guest_sock).expect("write v=3");
        guest_read_ack(&mut guest_sock, 1, 3);

        guest_shutdown(&mut guest_sock, font_id);
    });

    // Present #1 -> inject POINTER focus.
    let p1 = frescod.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("p1");
    frescod
        .ev_tx
        .send(vec![(
            control::EV_WINDOW_FOCUS_CHANGED,
            encode(&WindowFocusChangedEvent {
                window_id: p1.window_id,
                gained: true,
                cause: focus_cause::POINTER,
            })
            .expect("encode pointer focus"),
        )])
        .expect("send pointer focus");

    // Present #2 -> inject KEYBOARD focus.
    let p2 = frescod.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("p2");
    frescod
        .ev_tx
        .send(vec![(
            control::EV_WINDOW_FOCUS_CHANGED,
            encode(&WindowFocusChangedEvent {
                window_id: p2.window_id,
                gained: true,
                cause: focus_cause::KEYBOARD,
            })
            .expect("encode keyboard focus"),
        )])
        .expect("send keyboard focus");

    // Present #3 -> keyboard focus ring frame.
    let _p3 = frescod.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("p3");

    guest_thread.join().expect("guest join");
    bridge_handle.join().expect("bridge join").0.expect("bridge ok");
    frescod.handle.join().expect("frescod join");

    let ops = drain_recorded(&frescod.wire_rx);
    let frames = split_frames_by_present(&ops);
    assert_eq!(frames.len(), 3);

    let tok = AtriumSrgbTokens::LIGHT;
    let lin_halo = srgb_to_linear_rgba(tok.accent_bg);
    let lin_ring = srgb_to_linear_rgba(tok.focus_ring);
    let lin_body = srgb_to_linear_rgba(tok.accent_fill);

    // Frame #2 (POINTER): zero focus halo / focus ring!
    let f2 = decode_and_verify_frame("Scene 2a Pointer", 10, frames[1].1);
    assert!(
        !f2.rects
            .iter()
            .any(|(_, r)| rgba_approx_eq(r.r, r.g, r.b, r.a, lin_halo)
                || rgba_approx_eq(r.r, r.g, r.b, r.a, lin_ring)),
        "Pointer focus must suppress focus halo & ring"
    );

    // Frame #3 (KEYBOARD): outer +3px halo (r=9) < inner +1px ring (r=7) < body (r=6) under same parent!
    let f3 = decode_and_verify_frame("Scene 2b Keyboard", 10, frames[2].1);
    let (halo_id, halo) = f3
        .rects
        .iter()
        .find(|(_, r)| rgba_approx_eq(r.r, r.g, r.b, r.a, lin_halo))
        .expect("missing outer +3px accent_bg halo");
    let (ring_id, ring) = f3
        .rects
        .iter()
        .find(|(_, r)| rgba_approx_eq(r.r, r.g, r.b, r.a, lin_ring))
        .expect("missing inner +1px focus_ring");
    let (body_id, body) = f3
        .rects
        .iter()
        .find(|(_, r)| rgba_approx_eq(r.r, r.g, r.b, r.a, lin_body))
        .expect("missing button body");

    assert!(
        approx_eq(halo.x, 21.0, 1e-6)
            && approx_eq(halo.y, 21.0, 1e-6)
            && approx_eq(halo.w, 126.0, 1e-6)
            && approx_eq(halo.h, 38.0, 1e-6)
            && approx_eq(halo.radius, 9.0, 1e-6)
    );
    assert!(
        approx_eq(ring.x, 23.0, 1e-6)
            && approx_eq(ring.y, 23.0, 1e-6)
            && approx_eq(ring.w, 122.0, 1e-6)
            && approx_eq(ring.h, 34.0, 1e-6)
            && approx_eq(ring.radius, 7.0, 1e-6)
    );
    assert!(
        approx_eq(body.x, 24.0, 1e-6)
            && approx_eq(body.y, 24.0, 1e-6)
            && approx_eq(body.w, 120.0, 1e-6)
            && approx_eq(body.h, 32.0, 1e-6)
            && approx_eq(body.radius, 6.0, 1e-6)
    );

    let halo_place = f3.places.iter().find(|(id, _)| id == halo_id).expect("halo place").1;
    let ring_place = f3.places.iter().find(|(id, _)| id == ring_id).expect("ring place").1;
    let body_place = f3.places.iter().find(|(id, _)| id == body_id).expect("body place").1;
    assert_eq!(halo_place.parent, ring_place.parent);
    assert_eq!(ring_place.parent, body_place.parent);
    assert!(
        halo_place.order < ring_place.order && ring_place.order < body_place.order,
        "expected order(halo) < order(ring) < order(body), got {}, {}, {}",
        halo_place.order,
        ring_place.order,
        body_place.order
    );
}

// ---------------------------------------------------------------------------
// 3. Scene 3 — Textbox + 1.5px accent_fg Caret + FONT_OPEN/TEXT_MEASURE/TEXT_RUN
// ---------------------------------------------------------------------------

#[test]
fn scene_3_textbox_caret_and_text_run() {
    let (mut guest_sock, frescod, bridge_handle) =
        spawn_bridge_and_frescod(MockFrescodUiConfig::default());

    let (tmr_tx, tmr_rx) = mpsc::channel();
    let guest_thread = thread::spawn(move || {
        let (ap, font_id, tmr) = guest_handshake_and_font(&mut guest_sock);
        let _ = tmr_tx.send((font_id, tmr));
        let tok = AtriumSrgbTokens::for_scheme(ap.scheme);

        let mut f = ScenegraphUiFrame::new(1, 1, 0, 1, 640, 480, SCENEGRAPH_UI_FEATURES);
        f.group(30, None, 0, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], None, 1.0, 0);
        f.bordered_rect_rounded(
            31,
            32,
            Some(30),
            0,
            1,
            24.0,
            80.0,
            280.0,
            32.0,
            4.0,
            tok.border_strong,
            tok.bg_canvas,
        );
        f.rect_rounded(33, Some(30), 2, 84.0, 85.0, 64.0, 22.0, 2.0, tok.selection_bg);
        f.text_run(
            34,
            Some(30),
            3,
            font_id,
            15.0,
            400,
            36.0,
            88.0,
            tok.text_primary,
            "Hello Atrium",
        );
        f.rect_rounded(
            35,
            Some(30),
            4,
            36.0 + tmr.width_px,
            87.0,
            1.5,
            18.0,
            0.75,
            tok.accent_fg,
        );
        f.write_to(&mut guest_sock).expect("write Scene 3");
        guest_read_ack(&mut guest_sock, 1, 1);
        guest_shutdown(&mut guest_sock, font_id);
    });

    let _p1 = frescod.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("p1");
    let (font_id, tmr) = tmr_rx.recv_timeout(CHANNEL_TIMEOUT).expect("tmr");

    guest_thread.join().expect("guest join");
    bridge_handle.join().expect("bridge join").0.expect("bridge ok");
    frescod.handle.join().expect("frescod join");

    let ops = drain_recorded(&frescod.wire_rx);
    assert!(ops.iter().any(|m| m.op == control::OP_FONT_OPEN));
    assert!(ops.iter().any(|m| m.op == control::OP_TEXT_MEASURE));

    let frames = split_frames_by_present(&ops);
    assert_eq!(frames.len(), 1);
    let f = decode_and_verify_frame("Scene 3", 10, frames[0].1);

    let tok = AtriumSrgbTokens::LIGHT;
    let lin_border = srgb_to_linear_rgba(tok.border_strong);
    let lin_canvas = srgb_to_linear_rgba(tok.bg_canvas);
    let lin_sel = srgb_to_linear_rgba(tok.selection_bg);
    let lin_caret = srgb_to_linear_rgba(tok.accent_fg);
    let lin_text = srgb_to_linear_rgba(tok.text_primary);

    // Outer border (radius::XS = 4.0) + inner bg_canvas + selection_bg + 1.5px accent_fg caret
    assert!(f.rects.iter().any(|(_, r)| approx_eq(r.radius, 4.0, 1e-6)
        && approx_eq(r.h, 32.0, 1e-6)
        && rgba_approx_eq(r.r, r.g, r.b, r.a, lin_border)));
    assert!(f.rects.iter().any(|(_, r)| approx_eq(r.radius, 3.0, 1e-6)
        && rgba_approx_eq(r.r, r.g, r.b, r.a, lin_canvas)));
    assert!(f
        .rects
        .iter()
        .any(|(_, r)| rgba_approx_eq(r.r, r.g, r.b, r.a, lin_sel)));

    let (_, caret) = f
        .rects
        .iter()
        .find(|(_, r)| approx_eq(r.w, 1.5, 1e-6) && rgba_approx_eq(r.r, r.g, r.b, r.a, lin_caret))
        .expect("missing 1.5px accent_fg caret");
    assert!(
        approx_eq(caret.x, 36.0 + tmr.width_px, 1e-4),
        "caret x={} must equal 36.0 + measured width_px={}",
        caret.x,
        tmr.width_px
    );

    assert_eq!(f.text_runs.len(), 1);
    let tr = &f.text_runs[0];
    assert_eq!(tr.font_id, font_id);
    assert_eq!(tr.weight, 400);
    assert_eq!(tr.text, "Hello Atrium");
    assert!(rgba_approx_eq(tr.r, tr.g, tr.b, tr.a, lin_text));
}

// ---------------------------------------------------------------------------
// 4. Scene 4 — Live Light -> Dark Appearance Switch
// ---------------------------------------------------------------------------

#[test]
fn scene_4_live_light_to_dark_appearance_switch() {
    let (mut guest_sock, frescod, bridge_handle) =
        spawn_bridge_and_frescod(MockFrescodUiConfig::default());

    let guest_thread = thread::spawn(move || {
        let (init_ap, font_id, tmr) = guest_handshake_and_font(&mut guest_sock);
        assert_eq!(init_ap.scheme, appearance_scheme::LIGHT);

        let emit_themed = |sock: &mut UnixStream, version: u64, tok: &AtriumSrgbTokens| {
            let mut f = ScenegraphUiFrame::new(
                1,
                1,
                version.saturating_sub(1),
                version,
                640,
                480,
                SCENEGRAPH_UI_FEATURES,
            );
            f.group(10, None, 0, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], None, 1.0, 0);
            f.rect_rounded(11, Some(10), 0, 0.0, 0.0, 640.0, 480.0, 0.0, tok.bg_canvas);
            f.focus_ring(22, 23, Some(10), 1, 2, 24.0, 24.0, 120.0, 32.0, 6.0, tok);
            f.rect_rounded(24, Some(10), 3, 24.0, 24.0, 120.0, 32.0, 6.0, tok.accent_fill);
            f.bordered_rect_rounded(
                27,
                28,
                Some(10),
                4,
                5,
                156.0,
                24.0,
                120.0,
                32.0,
                6.0,
                tok.border_strong,
                tok.bg_elevated,
            );
            f.rect_rounded(33, Some(10), 6, 84.0, 85.0, 64.0, 22.0, 2.0, tok.selection_bg);
            f.rect_rounded(
                35,
                Some(10),
                7,
                36.0 + tmr.width_px,
                87.0,
                1.5,
                18.0,
                0.75,
                tok.accent_fg,
            );
            f.text_run(34, Some(10), 8, font_id, 15.0, 400, 36.0, 88.0, tok.text_primary, "Theme");
            f.write_to(sock).expect("write themed frame");
            guest_read_ack(sock, 1, version);
        };

        emit_themed(&mut guest_sock, 1, &AtriumSrgbTokens::LIGHT);

        // Await live Dark TAG_APPEARANCE.
        let dark_ap = match HostMessage::read_from(&mut guest_sock).expect("read Dark appearance") {
            Some(HostMessage::Appearance(ap)) => ap,
            other => panic!("expected live Appearance(DARK), got {other:?}"),
        };
        assert_eq!(dark_ap.scheme, appearance_scheme::DARK);

        emit_themed(&mut guest_sock, 2, &AtriumSrgbTokens::for_scheme(dark_ap.scheme));
        guest_shutdown(&mut guest_sock, font_id);
    });

    // Present #1 (Light) -> inject EV_APPEARANCE_CHANGED(DARK).
    let _p1 = frescod.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("p1");
    frescod
        .ev_tx
        .send(vec![(
            control::EV_APPEARANCE_CHANGED,
            encode(&AppearancePayload {
                scheme: appearance_scheme::DARK,
                high_contrast: false,
                accent: 0,
                text_size_milli: 1000,
            })
            .expect("encode Dark AppearancePayload"),
        )])
        .expect("send EV_APPEARANCE_CHANGED");

    // Present #2 (Dark).
    let _p2 = frescod.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("p2");

    guest_thread.join().expect("guest join");
    bridge_handle.join().expect("bridge join").0.expect("bridge ok");
    frescod.handle.join().expect("frescod join");

    let ops = drain_recorded(&frescod.wire_rx);
    let frames = split_frames_by_present(&ops);
    assert_eq!(frames.len(), 2);

    let f_light = decode_and_verify_frame("Scene 4 Light", 10, frames[0].1);
    let f_dark = decode_and_verify_frame("Scene 4 Dark", 10, frames[1].1);

    let light = AtriumSrgbTokens::LIGHT;
    let dark = AtriumSrgbTokens::DARK;

    // Verify Light canvas vs Dark canvas flipped via IEC sRGB->linear.
    let lin_light_canvas = srgb_to_linear_rgba(light.bg_canvas);
    let lin_dark_canvas = srgb_to_linear_rgba(dark.bg_canvas);
    assert!(f_light.rects.iter().any(|(_, r)| rgba_approx_eq(r.r, r.g, r.b, r.a, lin_light_canvas)));
    assert!(f_dark.rects.iter().any(|(_, r)| rgba_approx_eq(r.r, r.g, r.b, r.a, lin_dark_canvas)));
    assert!(!f_dark.rects.iter().any(|(_, r)| rgba_approx_eq(r.r, r.g, r.b, r.a, lin_light_canvas)));

    // Verify every Dark control token landed linearized in Frame #2.
    for (name, srgb) in [
        ("bg_elevated", dark.bg_elevated),
        ("border_strong", dark.border_strong),
        ("accent_fill", dark.accent_fill),
        ("accent_bg", dark.accent_bg),
        ("focus_ring", dark.focus_ring),
        ("selection_bg", dark.selection_bg),
        ("accent_fg", dark.accent_fg),
    ] {
        let lin = srgb_to_linear_rgba(srgb);
        assert!(
            f_dark
                .rects
                .iter()
                .any(|(_, r)| rgba_approx_eq(r.r, r.g, r.b, r.a, lin)),
            "Scene 4 Dark frame missing linearized {name}"
        );
    }

    let lin_dark_text = srgb_to_linear_rgba(dark.text_primary);
    assert!(
        f_dark
            .text_runs
            .iter()
            .any(|t| t.text == "Theme" && rgba_approx_eq(t.r, t.g, t.b, t.a, lin_dark_text)),
        "Scene 4 Dark text_primary did not switch to #FAFBFC"
    );
}

// ---------------------------------------------------------------------------
// 5. Scene 5 — Anchored Popup Menu (EV_POPUP_DISMISSED + Explicit POPUP_CLOSE
//    + HiDPI 2.0x Logical-Point Scaling + Parent default_window Preservation)
// ---------------------------------------------------------------------------

#[test]
fn scene_5_anchored_popup_menu() {
    let cfg = MockFrescodUiConfig {
        scale_milli: 2000, // 2.0x HiDPI
        ..Default::default()
    };
    let (mut guest_sock, frescod, bridge_handle) = spawn_bridge_and_frescod(cfg);

    let guest_thread = thread::spawn(move || {
        let (ap, font_id, _tmr) = guest_handshake_and_font(&mut guest_sock);
        let tok = AtriumSrgbTokens::for_scheme(ap.scheme);

        // Parent Frame v=1 (creates parent window -> fresco_id 10).
        let mut f1 = ScenegraphUiFrame::new(1, 1, 0, 1, 640, 480, SCENEGRAPH_UI_FEATURES);
        f1.rect_rounded(11, None, 0, 0.0, 0.0, 640.0, 480.0, 0.0, tok.bg_canvas);
        f1.write_to(&mut guest_sock).expect("parent v=1");
        guest_read_ack(&mut guest_sock, 1, 1);

        // Part A: Popup 100 -> server-driven EV_POPUP_DISMISSED + idempotent POPUP_CLOSE.
        // Parent logical points (24, 40, 120, 32), size 180x96 forwarded verbatim at 2.0x HiDPI (§12.5).
        GuestMessage::PopupOpen(PopupOpen {
            popup_id: SCENEGRAPH_UI_POPUP_WINDOW,
            parent_window: 1,
            anchor: [24.0, 40.0, 120.0, 32.0],
            side: popup_side::BELOW,
            align: popup_align::START,
            width: 180,
            height: 96,
            grab: true,
        })
        .write_to(&mut guest_sock)
        .expect("PopupOpen 100");
        GuestMessage::PopupPlace(PopupPlace {
            popup_id: SCENEGRAPH_UI_POPUP_WINDOW,
            anchor: [24.0, 40.0, 120.0, 32.0],
            side: popup_side::BELOW,
            align: popup_align::START,
            width: 180,
            height: 96,
        })
        .write_to(&mut guest_sock)
        .expect("PopupPlace 100");
        guest_sock.flush().expect("flush popup 100");

        // Expect EV_POPUP_PLACED forwarded verbatim in parent logical points (24, 72, 180, 96).
        match HostMessage::read_from(&mut guest_sock).expect("read PopupPlaced 100") {
            Some(HostMessage::PopupEvent(PopupEvent::Placed {
                popup_id,
                x,
                y,
                width,
                height,
                side,
            })) => {
                assert_eq!(popup_id, SCENEGRAPH_UI_POPUP_WINDOW);
                assert!(approx_eq(x, 24.0, 1e-3));
                assert!(approx_eq(y, 72.0, 1e-3));
                assert!(approx_eq(width, 180.0, 1e-3));
                assert!(approx_eq(height, 96.0, 1e-3));
                assert_eq!(side, popup_side::BELOW);
            }
            other => panic!("expected PopupEvent::Placed, got {other:?}"),
        }

        // Draw Atrium menu surface into popup 100 (must route with flags == 11).
        let mut fp = ScenegraphUiFrame::new(
            SCENEGRAPH_UI_POPUP_WINDOW,
            1,
            0,
            1,
            180,
            96,
            SCENEGRAPH_UI_FEATURES,
        );
        fp.group(10, None, 0, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], None, 1.0, 0);
        fp.bordered_rect_rounded(
            11,
            12,
            Some(10),
            0,
            1,
            0.0,
            0.0,
            180.0,
            96.0,
            8.0,
            tok.border_default,
            tok.bg_elevated,
        );
        fp.rect_rounded(13, Some(10), 2, 6.0, 8.0, 168.0, 28.0, 4.0, tok.selection_bg);
        fp.text_run(14, Some(10), 3, font_id, 13.0, 400, 16.0, 15.0, tok.text_primary, "Open Archive");
        fp.text_run(15, Some(10), 4, font_id, 13.0, 400, 16.0, 45.0, tok.text_primary, "Extract Here");
        fp.write_to(&mut guest_sock).expect("popup 100 frame");
        guest_read_ack(&mut guest_sock, SCENEGRAPH_UI_POPUP_WINDOW, 1);

        // Wait for EV_POPUP_DISMISSED, then send idempotent POPUP_CLOSE.
        match HostMessage::read_from(&mut guest_sock).expect("read PopupDismissed 100") {
            Some(HostMessage::PopupEvent(PopupEvent::Dismissed { popup_id, reason })) => {
                assert_eq!(popup_id, SCENEGRAPH_UI_POPUP_WINDOW);
                assert_eq!(reason, popup_dismiss::PRESS_OUTSIDE);
            }
            other => panic!("expected PopupEvent::Dismissed, got {other:?}"),
        }
        GuestMessage::PopupClose {
            popup_id: SCENEGRAPH_UI_POPUP_WINDOW,
        }
        .write_to(&mut guest_sock)
        .expect("idempotent PopupClose 100");
        guest_sock.flush().expect("flush close 100");

        // Part B: Popup 101 -> explicit guest POPUP_CLOSE path (parent logical points).
        GuestMessage::PopupOpen(PopupOpen {
            popup_id: 101,
            parent_window: 1,
            anchor: [20.0, 30.0, 50.0, 20.0],
            side: popup_side::RIGHT,
            align: popup_align::CENTER,
            width: 100,
            height: 60,
            grab: false,
        })
        .write_to(&mut guest_sock)
        .expect("PopupOpen 101");
        let mut fp2 = ScenegraphUiFrame::new(101, 1, 0, 1, 100, 60, SCENEGRAPH_UI_FEATURES);
        fp2.rect_rounded(1, None, 0, 0.0, 0.0, 100.0, 60.0, 8.0, tok.bg_elevated);
        fp2.write_to(&mut guest_sock).expect("popup 101 frame");
        guest_read_ack(&mut guest_sock, 101, 1);

        GuestMessage::PopupClose { popup_id: 101 }
            .write_to(&mut guest_sock)
            .expect("explicit PopupClose 101");
        guest_sock.flush().expect("flush close 101");

        // Subsequent parent Frame v=2 MUST still route to parent window 10 (default_window preserved!).
        let mut f2 = ScenegraphUiFrame::new(1, 1, 1, 2, 640, 480, SCENEGRAPH_UI_FEATURES);
        f2.rect_rounded(12, None, 0, 10.0, 10.0, 80.0, 32.0, 6.0, tok.bg_surface);
        f2.write_to(&mut guest_sock).expect("parent v=2");
        guest_read_ack(&mut guest_sock, 1, 2);

        guest_shutdown(&mut guest_sock, font_id);
    });

    // Present #1: parent window 10.
    let p_parent1 = frescod.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("parent p1");
    assert_eq!(p_parent1.window_id, 10);

    // Wait for OP_POPUP_PLACE on popup 11 -> inject EV_POPUP_PLACED in logical points.
    let placed_notice = frescod
        .popup_place_rx
        .recv_timeout(CHANNEL_TIMEOUT)
        .expect("OP_POPUP_PLACE");
    assert_eq!(placed_notice.window_id, 11);
    frescod
        .ev_tx
        .send(vec![(
            control::EV_POPUP_PLACED,
            encode(&PopupPlacedEvent {
                window_id: 11,
                x: 24.0,
                y: 72.0,
                width: 180.0,
                height: 96.0,
                side: popup_side::BELOW,
            })
            .expect("encode PopupPlacedEvent"),
        )])
        .expect("send EV_POPUP_PLACED");

    // Present #2: popup 11 -> inject EV_POPUP_DISMISSED.
    let p_popup1 = frescod.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("popup 11 present");
    assert_eq!(p_popup1.window_id, 11);
    frescod
        .ev_tx
        .send(vec![(
            control::EV_POPUP_DISMISSED,
            encode(&PopupDismissedEvent {
                window_id: 11,
                reason: popup_dismiss::PRESS_OUTSIDE,
            })
            .expect("encode PopupDismissedEvent"),
        )])
        .expect("send EV_POPUP_DISMISSED");

    // Present #3: popup 12 (explicit POPUP_CLOSE).
    let p_popup2 = frescod.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("popup 12 present");
    assert_eq!(p_popup2.window_id, 12);

    // Present #4: parent window 10 again.
    let p_parent2 = frescod.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("parent p2");
    assert_eq!(p_parent2.window_id, 10);

    guest_thread.join().expect("guest join");
    let (bridge_res, open_fonts, open_popups) = bridge_handle.join().expect("bridge join");
    bridge_res.expect("bridge ok");
    assert_eq!(open_fonts, 0);
    assert_eq!(open_popups, 0);
    frescod.handle.join().expect("frescod join");

    let ops = drain_recorded(&frescod.wire_rx);
    let frames = split_frames_by_present(&ops);
    assert_eq!(frames.len(), 4);

    // Verify OP_POPUP_CREATE and OP_POPUP_PLACE preserve parent logical points verbatim at 2.0x HiDPI (§12.5).
    let popup_creates: Vec<PopupCreatePayload> = ops
        .iter()
        .filter(|m| m.op == control::OP_POPUP_CREATE)
        .map(|m| decode(&m.payload).expect("PopupCreatePayload"))
        .collect();
    assert_eq!(popup_creates.len(), 2);
    assert_eq!(popup_creates[0].parent, 10);
    assert_eq!(popup_creates[0].anchor, [24.0, 40.0, 120.0, 32.0]);
    assert_eq!(popup_creates[0].width, 180);
    assert_eq!(popup_creates[0].height, 96);
    assert!(popup_creates[0].grab);

    let popup_places: Vec<PopupPlacePayload> = ops
        .iter()
        .filter(|m| m.op == control::OP_POPUP_PLACE)
        .map(|m| decode(&m.payload).expect("PopupPlacePayload"))
        .collect();
    assert_eq!(popup_places.len(), 1);
    assert_eq!(popup_places[0].window_id, 11);
    assert_eq!(popup_places[0].anchor, [24.0, 40.0, 120.0, 32.0]);
    assert_eq!(popup_places[0].width, 180);
    assert_eq!(popup_places[0].height, 96);

    // Verify popup 11 frame routed with flags == 11 and Atrium menu surface tokens.
    let f_p1 = decode_and_verify_frame("Scene 5 Popup 11", 11, frames[1].1);
    let tok = AtriumSrgbTokens::LIGHT;
    assert!(f_p1.rects.iter().any(|(_, r)| approx_eq(r.radius, 8.0, 1e-6)
        && rgba_approx_eq(r.r, r.g, r.b, r.a, srgb_to_linear_rgba(tok.border_default))));
    assert!(f_p1.rects.iter().any(|(_, r)| approx_eq(r.h, 28.0, 1e-6)
        && rgba_approx_eq(r.r, r.g, r.b, r.a, srgb_to_linear_rgba(tok.selection_bg))));
    assert_eq!(f_p1.text_runs.len(), 2);

    // Verify popup 12 routed with flags == 12, AND subsequent parent frame routed with flags == 10!
    let _f_p2 = decode_and_verify_frame("Scene 5 Popup 12", 12, frames[2].1);
    let _f_parent2 = decode_and_verify_frame("Scene 5 Parent Restored", 10, frames[3].1);

    // Verify OP_WINDOW_DESTROY emitted for popup 11 (via EV_POPUP_DISMISSED), popup 12 (via explicit POPUP_CLOSE), and parent 10.
    let destroyed: Vec<u32> = ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_DESTROY)
        .map(|m| decode::<WindowDestroyPayload>(&m.payload).expect("WindowDestroyPayload").window_id)
        .collect();
    assert!(destroyed.contains(&11), "missing OP_WINDOW_DESTROY for popup 11");
    assert!(destroyed.contains(&12), "missing OP_WINDOW_DESTROY for popup 12");
    assert!(destroyed.contains(&10), "missing OP_WINDOW_DESTROY for parent 10");
}

// ---------------------------------------------------------------------------
// 6. Scene 6 — Hybrid Vector + NODE_SET_TEXTURE_XF UV-Slice Fallback
// ---------------------------------------------------------------------------

#[test]
fn scene_6_hybrid_vector_and_texture_xf_fallback() {
    let (mut guest_sock, frescod, bridge_handle) =
        spawn_bridge_and_frescod(MockFrescodUiConfig::default());

    let guest_thread = thread::spawn(move || {
        let (ap, font_id, _tmr) = guest_handshake_and_font(&mut guest_sock);
        let tok = AtriumSrgbTokens::for_scheme(ap.scheme);

        let mut pixels = vec![0u8; 64 * 64 * 4];
        for px in pixels.as_chunks_mut::<4>().0 {
            px[0] = 189;
            px[1] = 127;
            px[2] = 58;
            px[3] = 255;
        }

        let mut f = ScenegraphUiFrame::new(1, 1, 0, 1, 640, 480, SCENEGRAPH_UI_FEATURES);
        // Use non-default guest slot_id = 7 to verify bridge translates guest slot_id -> fresco_slot_id!
        f.push_blob_and_slot(7, 64, 64, PixelFormat::Rgba8, pixels);
        f.group(40, None, 0, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], None, 1.0, 0);
        // order 0: native vector below
        f.rect_rounded(41, Some(40), 0, 24.0, 140.0, 160.0, 80.0, 6.0, tok.bg_elevated);
        // order 1: owner-drawn TEXTURE_XF UV slice + clip
        f.texture_xf(
            42,
            Some(40),
            1,
            7,
            [1.0, 0.0, 0.0, 1.0, 40.0, 156.0],
            32.0,
            32.0,
            [0.25, 0.25, 0.75, 0.75],
            1.0,
            Some([40.0, 156.0, 72.0, 188.0]),
        );
        // order 2: native vector above
        f.rect_rounded(43, Some(40), 2, 56.0, 172.0, 112.0, 32.0, 6.0, tok.accent_fill);
        f.write_to(&mut guest_sock).expect("write Scene 6");
        guest_read_ack(&mut guest_sock, 1, 1);
        guest_shutdown(&mut guest_sock, font_id);
    });

    let _p1 = frescod.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("p1");
    guest_thread.join().expect("guest join");
    bridge_handle.join().expect("bridge join").0.expect("bridge ok");
    frescod.handle.join().expect("frescod join");

    let ops = drain_recorded(&frescod.wire_rx);
    let frames = split_frames_by_present(&ops);
    assert_eq!(frames.len(), 1);
    let f = decode_and_verify_frame("Scene 6", 10, frames[0].1);

    // SlotSetPayload bound a translated Fresco slot_id (1, NOT raw guest 7).
    assert_eq!(f.slot_sets.len(), 1);
    let fresco_slot_id = f.slot_sets[0].slot_id;
    assert_ne!(fresco_slot_id, 7, "guest slot_id must be translated to Fresco slot_id");

    assert_eq!(f.texture_xfs.len(), 1);
    let (tex_node_id, tex) = &f.texture_xfs[0];
    assert_eq!(tex.slot_id, fresco_slot_id);
    assert_eq!(tex.uv_rect, [0.25, 0.25, 0.75, 0.75]);
    assert_eq!(tex.transform, [1.0, 0.0, 0.0, 1.0, 40.0, 156.0]);
    assert_eq!(tex.clip, Some([40.0, 156.0, 72.0, 188.0]));
    assert!(approx_eq(tex.w, 32.0, 1e-6) && approx_eq(tex.h, 32.0, 1e-6));

    // Strict Z-order interleaving: order(vector_below) < order(texture_xf) < order(vector_above) under same parent group!
    let tok = AtriumSrgbTokens::LIGHT;
    let (below_id, _) = f
        .rects
        .iter()
        .find(|(_, r)| rgba_approx_eq(r.r, r.g, r.b, r.a, srgb_to_linear_rgba(tok.bg_elevated)))
        .expect("missing below vector rect");
    let (above_id, _) = f
        .rects
        .iter()
        .find(|(_, r)| rgba_approx_eq(r.r, r.g, r.b, r.a, srgb_to_linear_rgba(tok.accent_fill)))
        .expect("missing above vector rect");

    let below_p = f.places.iter().find(|(id, _)| id == below_id).expect("below place").1;
    let tex_p = f.places.iter().find(|(id, _)| id == tex_node_id).expect("tex place").1;
    let above_p = f.places.iter().find(|(id, _)| id == above_id).expect("above place").1;

    assert!(below_p.parent.is_some());
    assert_eq!(below_p.parent, tex_p.parent);
    assert_eq!(tex_p.parent, above_p.parent);
    assert!(
        below_p.order < tex_p.order && tex_p.order < above_p.order,
        "expected order(below) < order(texture_xf) < order(above), got {}, {}, {}",
        below_p.order,
        tex_p.order,
        above_p.order
    );
}

// ---------------------------------------------------------------------------
// 7. Full Continuous 6-Scene Session (`MockGuestScenario::ScenegraphUi` &
//    `run_scenegraph_ui_mock_guest`)
// ---------------------------------------------------------------------------

#[test]
fn scenegraph_ui_full_six_scene_end_to_end_session() {
    // 7a: Direct `run_scenegraph_ui_mock_guest` with full report verification.
    let (mut guest_sock, frescod, bridge_handle) =
        spawn_bridge_and_frescod(MockFrescodUiConfig::default());

    let guest_thread = thread::spawn(move || run_scenegraph_ui_mock_guest(&mut guest_sock, 640, 480));

    // Present #1 (Scene 1 Light buttons) -> inject POINTER focus.
    let p1 = frescod.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("p1");
    assert_eq!(p1.window_id, 10);
    assert_eq!(p1.seq, 1);
    frescod
        .ev_tx
        .send(vec![(
            control::EV_WINDOW_FOCUS_CHANGED,
            encode(&WindowFocusChangedEvent {
                window_id: 10,
                gained: true,
                cause: focus_cause::POINTER,
            })
            .expect("encode pointer focus"),
        )])
        .expect("send pointer focus");

    // Present #2 (Scene 2a pointer focus, no ring) -> inject KEYBOARD focus.
    let p2 = frescod.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("p2");
    assert_eq!(p2.window_id, 10);
    frescod
        .ev_tx
        .send(vec![(
            control::EV_WINDOW_FOCUS_CHANGED,
            encode(&WindowFocusChangedEvent {
                window_id: 10,
                gained: true,
                cause: focus_cause::KEYBOARD,
            })
            .expect("encode keyboard focus"),
        )])
        .expect("send keyboard focus");

    // Present #3 (Scene 2b keyboard focus ring) -> guest immediately proceeds to Scene 3 (v=4).
    let p3 = frescod.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("p3");
    assert_eq!(p3.window_id, 10);

    // Present #4 (Scene 3 textbox + caret) -> inject live EV_APPEARANCE_CHANGED(DARK).
    let p4 = frescod.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("p4");
    assert_eq!(p4.window_id, 10);
    frescod
        .ev_tx
        .send(vec![(
            control::EV_APPEARANCE_CHANGED,
            encode(&AppearancePayload {
                scheme: appearance_scheme::DARK,
                high_contrast: false,
                accent: 0,
                text_size_milli: 1000,
            })
            .expect("encode dark appearance"),
        )])
        .expect("send dark appearance");

    // Present #5 (Scene 4 Dark re-theme) -> guest opens & places popup 100 (fresco_id 11).
    let p5 = frescod.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("p5");
    assert_eq!(p5.window_id, 10);

    let place_notice = frescod
        .popup_place_rx
        .recv_timeout(CHANNEL_TIMEOUT)
        .expect("popup place");
    assert_eq!(place_notice.window_id, 11);
    frescod
        .ev_tx
        .send(vec![(
            control::EV_POPUP_PLACED,
            encode(&PopupPlacedEvent {
                window_id: 11,
                x: 24.0,
                y: 56.0,
                width: 180.0,
                height: 96.0,
                side: popup_side::BELOW,
            })
            .expect("encode popup placed"),
        )])
        .expect("send popup placed");

    // Present #6 (Scene 5 Popup 11) -> inject EV_POPUP_DISMISSED.
    let p6 = frescod.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("p6");
    assert_eq!(p6.window_id, 11);
    frescod
        .ev_tx
        .send(vec![(
            control::EV_POPUP_DISMISSED,
            encode(&PopupDismissedEvent {
                window_id: 11,
                reason: popup_dismiss::PRESS_OUTSIDE,
            })
            .expect("encode popup dismissed"),
        )])
        .expect("send popup dismissed");

    // Present #7 (Scene 6 Hybrid vector + TEXTURE_XF on parent window 10).
    let p7 = frescod.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("p7");
    assert_eq!(p7.window_id, 10);

    let report = guest_thread
        .join()
        .expect("guest join")
        .expect("run_scenegraph_ui_mock_guest ok");
    let (bridge_res, open_fonts, open_popups) = bridge_handle.join().expect("bridge join");
    bridge_res.expect("bridge ok");
    assert_eq!(open_fonts, 0);
    assert_eq!(open_popups, 0);
    frescod.handle.join().expect("frescod join");

    assert_eq!(report.initial_appearance.scheme, appearance_scheme::LIGHT);
    assert_eq!(report.live_appearances.len(), 1);
    assert_eq!(report.live_appearances[0].scheme, appearance_scheme::DARK);
    assert_eq!(
        report.focus_causes,
        vec![(true, focus_cause::POINTER), (true, focus_cause::KEYBOARD)]
    );
    assert!(matches!(
        report.popup_placed,
        Some(PopupEvent::Placed { popup_id: 100, .. })
    ));
    assert!(matches!(
        report.popup_dismissed,
        Some(PopupEvent::Dismissed { popup_id: 100, .. })
    ));
    assert_eq!(report.acks_received, 7);
    assert_eq!(
        report.frames_presented,
        vec![(1, 1), (1, 2), (1, 3), (1, 4), (1, 5), (100, 1), (1, 6)]
    );

    let ops = drain_recorded(&frescod.wire_rx);
    let frames = split_frames_by_present(&ops);
    assert_eq!(frames.len(), 7);
    let expected_windows = [10u32, 10, 10, 10, 10, 11, 10];
    for (i, ((win, slice), expected_win)) in frames.iter().zip(expected_windows).enumerate() {
        assert_eq!(*win, expected_win);
        let decoded = decode_and_verify_frame(&format!("FullSession Frame #{}", i + 1), expected_win, slice);
        assert_eq!(decoded.window_id, expected_win);
        if i == 6 {
            assert_eq!(decoded.texture_xfs.len(), 1);
            assert_eq!(decoded.slot_sets.len(), 1);
        }
    }

    // Verify clean font close & window destroy for both popup 11 and parent 10.
    assert!(ops.iter().any(|m| {
        m.op == control::OP_FONT_CLOSE
            && decode::<FontClosePayload>(&m.payload)
                .map(|p| p.font_id == report.font_id)
                .unwrap_or(false)
    }));
    let destroyed: Vec<u32> = ops
        .iter()
        .filter(|m| m.op == control::OP_WINDOW_DESTROY)
        .map(|m| decode::<WindowDestroyPayload>(&m.payload).expect("destroy").window_id)
        .collect();
    assert!(destroyed.contains(&11) && destroyed.contains(&10));

    // 7b: Also verify `run_mock_guest_on_stream(..., MockGuestScenario::ScenegraphUi { .. }, None)` wrapper!
    let (guest_sock2, frescod2, bridge_handle2) =
        spawn_bridge_and_frescod(MockFrescodUiConfig::default());
    let guest_thread2 = thread::spawn(move || {
        run_mock_guest_on_stream(
            guest_sock2,
            MockGuestScenario::ScenegraphUi {
                width: 640,
                height: 480,
            },
            None,
        )
    });

    let _ = frescod2.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("s2 p1");
    frescod2
        .ev_tx
        .send(vec![(
            control::EV_WINDOW_FOCUS_CHANGED,
            encode(&WindowFocusChangedEvent {
                window_id: 10,
                gained: true,
                cause: focus_cause::POINTER,
            })
            .expect("encode"),
        )])
        .expect("send");
    let _ = frescod2.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("s2 p2");
    frescod2
        .ev_tx
        .send(vec![(
            control::EV_WINDOW_FOCUS_CHANGED,
            encode(&WindowFocusChangedEvent {
                window_id: 10,
                gained: true,
                cause: focus_cause::KEYBOARD,
            })
            .expect("encode"),
        )])
        .expect("send");
    let _ = frescod2.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("s2 p3");
    let _ = frescod2.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("s2 p4");
    frescod2
        .ev_tx
        .send(vec![(
            control::EV_APPEARANCE_CHANGED,
            encode(&AppearancePayload {
                scheme: appearance_scheme::DARK,
                high_contrast: false,
                accent: 0,
                text_size_milli: 1000,
            })
            .expect("encode"),
        )])
        .expect("send");
    let _ = frescod2.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("s2 p5");
    let _ = frescod2
        .popup_place_rx
        .recv_timeout(CHANNEL_TIMEOUT)
        .expect("s2 popup_place");
    frescod2
        .ev_tx
        .send(vec![(
            control::EV_POPUP_PLACED,
            encode(&PopupPlacedEvent {
                window_id: 11,
                x: 24.0,
                y: 56.0,
                width: 180.0,
                height: 96.0,
                side: popup_side::BELOW,
            })
            .expect("encode"),
        )])
        .expect("send");
    let _ = frescod2.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("s2 p6");
    frescod2
        .ev_tx
        .send(vec![(
            control::EV_POPUP_DISMISSED,
            encode(&PopupDismissedEvent {
                window_id: 11,
                reason: popup_dismiss::PRESS_OUTSIDE,
            })
            .expect("encode"),
        )])
        .expect("send");
    let _ = frescod2.present_rx.recv_timeout(CHANNEL_TIMEOUT).expect("s2 p7");

    let mock_report = guest_thread2
        .join()
        .expect("guest2 join")
        .expect("MockGuestScenario::ScenegraphUi ok");
    assert_eq!(mock_report.acks_received, 7);
    bridge_handle2.join().expect("bridge2 join").0.expect("bridge2 ok");
    frescod2.handle.join().expect("frescod2 join");
}

// ---------------------------------------------------------------------------
// 8. Synchronous `FrescoBridge::serve_fen1_stream_v2` Single-Pass Showcase Smoke
// ---------------------------------------------------------------------------

#[test]
fn scenegraph_ui_serve_fen1_stream_v2_single_pass_smoke() {
    let (client_s, server_s) = UnixStream::pair().expect("fresco pair");
    client_s
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    client_s
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("write timeout");
    let frescod = spawn_mock_frescod_ui(server_s, MockFrescodUiConfig::default());
    let fresco = FrescoConn::wrap(client_s).expect("FrescoConn::wrap");

    let (mut guest_sock, mut host_sock) = UnixStream::pair().expect("fen1 pair");
    host_sock
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("host read timeout");
    host_sock
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("host write timeout");

    let guest_thread =
        thread::spawn(move || run_scenegraph_ui_single_pass_showcase(&mut guest_sock, 640, 480));

    let mut bridge = FrescoBridge::new(fresco, FrescoBridgeConfig::default());
    let mem = SliceGuestMemory::default();
    let mut host_writer = host_sock.try_clone().expect("try_clone");
    let records = bridge
        .serve_fen1_stream_v2(&mut host_sock, &mut host_writer, &mem)
        .expect("serve_fen1_stream_v2");
    assert!(records >= 5, "expected multiple FEN1 v2 records, got {records}");
    assert_eq!(bridge.open_font_count(), 0);
    assert_eq!(bridge.popup_count(), 0);
    drop(bridge);

    let report = guest_thread
        .join()
        .expect("guest join")
        .expect("single pass showcase ok");
    assert_eq!(report.acks_received, 1);
    assert_eq!(report.frames_presented, vec![(1, 1)]);
    frescod.handle.join().expect("frescod join");

    let ops = drain_recorded(&frescod.wire_rx);
    let frames = split_frames_by_present(&ops);
    assert_eq!(frames.len(), 1);
    let f = decode_and_verify_frame("SinglePass Showcase", 10, frames[0].1);
    assert!(!f.groups.is_empty());
    assert_eq!(f.texture_xfs.len(), 1);
    assert_eq!(f.text_runs.len(), 3); // Apply, Cancel, Hello Atrium
}

// ---------------------------------------------------------------------------
// 9. Exhaustive 256-Byte IEC 61966-2-1 sRGB -> Linear & Pergola Parity
// ---------------------------------------------------------------------------

#[test]
fn srgb_to_linear_iec_61966_2_1_exhaustive_256_bytes_and_pergola_parity() {
    fn iec_f32(b: u8) -> f32 {
        let v = f32::from(b) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }
    fn iec_f64(b: u8) -> f64 {
        let v = f64::from(b) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }

    let mut prev = -1.0f32;
    for b in 0u8..=255u8 {
        let actual = srgb_byte_to_linear(b);
        let expected_f32 = iec_f32(b);
        let expected_f64 = iec_f64(b);

        assert_eq!(
            actual.to_bits(),
            expected_f32.to_bits(),
            "bit mismatch at sRGB byte {b}"
        );
        assert!(
            (f64::from(actual) - expected_f64).abs() <= 1e-6,
            "f64 delta > 1e-6 at sRGB byte {b}: actual={actual} ref={expected_f64}"
        );
        assert!(actual > prev, "non-monotonic at sRGB byte {b}");
        prev = actual;

        let lin_rgba = srgb_to_linear_rgba([b, b, b, b]);
        let expected_a = f32::from(b) / 255.0;
        assert_eq!(lin_rgba[0].to_bits(), expected_f32.to_bits());
        assert_eq!(lin_rgba[1].to_bits(), expected_f32.to_bits());
        assert_eq!(lin_rgba[2].to_bits(), expected_f32.to_bits());
        assert_eq!(lin_rgba[3].to_bits(), expected_a.to_bits());

        // srgb_rgba_to_f32 MUST remain unlinearized sRGB (used for GradientStop).
        let srgb_f32 = srgb_rgba_to_f32([b, b, b, b]);
        assert_eq!(srgb_f32[0].to_bits(), expected_a.to_bits());
        assert_eq!(srgb_f32[1].to_bits(), expected_a.to_bits());
        assert_eq!(srgb_f32[2].to_bits(), expected_a.to_bits());
        assert_eq!(srgb_f32[3].to_bits(), expected_a.to_bits());
    }

    // Explicit toe/knee boundaries (0, 10, 11, 128, 255).
    assert_eq!(srgb_byte_to_linear(0), 0.0);
    assert_eq!(srgb_byte_to_linear(255), 1.0);
    assert_eq!(
        srgb_byte_to_linear(10).to_bits(),
        ((10.0f32 / 255.0) / 12.92).to_bits()
    );
    assert_eq!(
        srgb_byte_to_linear(11).to_bits(),
        (((11.0f32 / 255.0 + 0.055) / 1.055).powf(2.4)).to_bits()
    );
    assert!((srgb_byte_to_linear(128) - 0.215_860_5).abs() < 1e-6);

    // Cross-check `pergola/src/color.rs` uses the exact same IEC 61966-2-1 constants.
    let pergola_color_src = include_str!("../../../pergola/src/color.rs");
    for token in ["0.04045", "12.92", "0.055", "1.055", "2.4"] {
        assert!(
            pergola_color_src.contains(token),
            "pergola/src/color.rs missing IEC 61966-2-1 constant {token}"
        );
    }

    // Verify every AtriumSrgbTokens::LIGHT & DARK token passes WCAG contrast floors and zero #0078D7.
    let luminance = |rgba: [u8; 4]| -> f32 {
        let lin = srgb_to_linear_rgba(rgba);
        0.2126 * lin[0] + 0.7152 * lin[1] + 0.0722 * lin[2]
    };
    let contrast = |fg: [u8; 4], bg: [u8; 4]| -> f32 {
        let a = luminance(fg);
        let b = luminance(bg);
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    };

    for (name, tok) in [
        ("Light", AtriumSrgbTokens::LIGHT),
        ("Dark", AtriumSrgbTokens::DARK),
    ] {
        assert!(contrast(tok.text_primary, tok.bg_canvas) >= 10.0, "{name} text_primary");
        assert!(contrast(tok.text_secondary, tok.bg_canvas) >= 4.5, "{name} text_secondary");
        assert!(contrast(tok.text_on_accent, tok.accent_fill) >= 4.5, "{name} text_on_accent/accent_fill");
        assert!(contrast(tok.text_on_accent, tok.danger_fill) >= 4.5, "{name} text_on_accent/danger_fill");
        assert!(contrast(tok.accent_fg, tok.bg_canvas) >= 4.5, "{name} accent_fg");
        assert!(contrast(tok.border_control, tok.bg_canvas) >= 3.0, "{name} border_control");
        assert!(contrast(tok.focus_ring, tok.bg_canvas) >= 3.0, "{name} focus_ring");

        for rgba in [
            tok.bg_window,
            tok.bg_canvas,
            tok.bg_surface,
            tok.bg_elevated,
            tok.border_default,
            tok.border_strong,
            tok.border_control,
            tok.text_primary,
            tok.text_secondary,
            tok.text_on_accent,
            tok.accent_fg,
            tok.accent_fill,
            tok.accent_bg,
            tok.focus_ring,
            tok.selection_bg,
            tok.selection_idle,
            tok.danger_fill,
        ] {
            let lin = srgb_to_linear_rgba(rgba);
            assert_not_tech_blue(lin[0], lin[1], lin[2], name);
        }
    }
}
