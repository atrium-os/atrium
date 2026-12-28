use std::collections::HashMap;
use std::io::Cursor;
use std::os::unix::net::UnixStream;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use aqueduct::{classes::CLASS_DISPLAY, flag, Connection as AqConn, MAX_PAYLOAD};
use fresco_client::Connection as FrescoConn;
use fresco_protocol::{
    control, decode, encode, popup_align, popup_side, InputKeyEvent, InputPointerButtonEvent,
    InputPointerMotionEvent, InputPointerScrollEvent, PopupPlacedEvent, SlotReleasedEvent,
    SlotSetPayload, SlotSetShmPayload, SlotUpdateRegionPayload, WindowCloseRequestedEvent,
    WindowCreateReply, WindowFocusChangedEvent, WindowPresentDamagePayload, WindowResizedEvent,
    WindowSetTitlePayload,
};
use peregrinus_bridge::shm::{REQUIRED_SHM_SEALS, SHM_SEAL_GROW, SHM_SEAL_SHRINK};
use peregrinus_bridge::{
    convert_to_rgba8, encode_vaud, open_url_on_stream, plan_horizontal_bands, pump_vaud_stream,
    run_cli_bundle, run_mock_guest_on_stream, validate_http_url, validate_shm_fd_metadata,
    AudioSink, BridgeError, ClipboardOutcome, FrescoBridge, FrescoBridgeConfig,
    MockCliGuestBackend, MockGuestScenario, SealedShmBuffer, ShmSlotRing, SilenceSink,
    SliceGuestMemory, TabulaClient, TextureBudget, VaudRecord, MAX_BAND_BYTES,
    MAX_RING_BUFFERS, MAX_TEXTURE_BYTES, MIN_RING_BUFFERS,
};
use peregrinus_manifest::PeregrinusManifest;
use peregrinus_wire::{
    Ack, GuestMessage, HostMessage, InputEvent, PixelFormat, WindowHeader,
};
use tabula::gate::Fake;
use tabula::personas::Fixed;
use tabula::server::{serve as serve_tabula, Shared as TabulaShared};

#[derive(Debug, Clone)]
struct RecordedWire {
    op: u16,
    payload: Vec<u8>,
}

type MockFrescodHandle = (
    mpsc::Receiver<RecordedWire>,
    mpsc::Sender<Vec<(u16, Vec<u8>)>>,
    thread::JoinHandle<()>,
);

fn spawn_mock_frescod(stream: UnixStream, _max_ops: usize) -> MockFrescodHandle {
    let (tx, rx) = mpsc::channel();
    let (ev_tx, ev_rx) = mpsc::channel::<Vec<(u16, Vec<u8>)>>();
    let handle = thread::spawn(move || {
        let mut conn = AqConn::wrap(stream).expect("mock frescod wrap");
        conn.set_cache_cap(64 * 1024 * 1024);
        let mut next_win = 10u32;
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
                        payload: msg.payload.clone(),
                    });
                    match msg.op {
                        control::OP_WINDOW_CREATE | control::OP_POPUP_CREATE => {
                            let id = next_win;
                            next_win += 1;
                            let reply = encode(&WindowCreateReply {
                                window_id: id,
                                scale_milli: 2000,
                            })
                            .unwrap();
                            let _ = conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &reply);
                        }
                        control::OP_POPUP_PLACE => {
                            let _ = conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &[]);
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

#[test]
fn pixel_swizzle_and_tiling_respect_16mib_and_96mib_limits() {
    // 1. BGRA -> RGBA and XRGB -> RGBA swizzle.
    let bgra = vec![0x11, 0x22, 0x33, 0x44, 0xAA, 0xBB, 0xCC, 0xDD];
    let rgba = convert_to_rgba8(&bgra, 2, 1, 8, PixelFormat::Bgra8).unwrap();
    assert_eq!(rgba, vec![0x33, 0x22, 0x11, 0x44, 0xCC, 0xBB, 0xAA, 0xDD]);
    let xrgb = convert_to_rgba8(&bgra, 2, 1, 8, PixelFormat::Xrgb8).unwrap();
    assert_eq!(xrgb, vec![0x33, 0x22, 0x11, 0xFF, 0xCC, 0xBB, 0xAA, 0xFF]);

    // 2. >16 MiB horizontal band tiling (3840x2160x4 = 33,177,600 B).
    let bands = plan_horizontal_bands(3840, 2160, MAX_BAND_BYTES).unwrap();
    assert!(bands.len() >= 2, "4K surface must split into >=2 bands");
    let mut covered_rows = 0u32;
    let mut covered_bytes = 0usize;
    for b in &bands {
        assert_eq!(b.y, covered_rows);
        assert!(b.byte_len <= MAX_BAND_BYTES);
        covered_rows += b.height;
        covered_bytes += b.byte_len;
    }
    assert_eq!(covered_rows, 2160);
    assert_eq!(covered_bytes, 3840 * 2160 * 4);

    // 3. 96 MiB texture budget accounting.
    let mut budget = TextureBudget::new();
    assert_eq!(MAX_TEXTURE_BYTES, 96 * 1024 * 1024);
    budget.reserve(1, 1, 32 * 1024 * 1024).unwrap();
    budget.reserve(2, 1, 32 * 1024 * 1024).unwrap();
    let err = budget.reserve(3, 1, 36 * 1024 * 1024).unwrap_err();
    assert!(matches!(err, BridgeError::TextureBudgetExceeded { .. }));
    budget.release_window(1);
    budget.reserve(3, 1, 36 * 1024 * 1024).unwrap();
}

#[test]
fn path_a_window_popup_title_and_20mib_tiled_frame_over_fen1() {
    let (client_s, server_s) = UnixStream::pair().unwrap();
    client_s
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    server_s
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();

    let (rx, _ev_tx, server_thread) = spawn_mock_frescod(server_s, 200);
    let fresco = FrescoConn::wrap(client_s).unwrap();
    let mut bridge = FrescoBridge::new(fresco, FrescoBridgeConfig::default());

    // Create window, set title, create/place popup via Path A ops.
    let fwin = bridge.ensure_window(1, 640, 480).unwrap();
    assert_eq!(fwin, 10);
    bridge.set_window_title(1, "Peregrinus Test").unwrap();
    let fpopup = bridge
        .create_popup(
            2,
            1,
            [10.0, 20.0, 40.0, 24.0],
            popup_side::BELOW,
            popup_align::START,
            120,
            80,
            true,
        )
        .unwrap();
    assert_eq!(fpopup, 11);
    bridge
        .place_popup(
            2,
            [12.0, 22.0, 40.0, 24.0],
            popup_side::BELOW,
            popup_align::START,
            120,
            80,
        )
        .unwrap();

    // Drive mock guest over FEN1 socketpair with 2560x2048 (20 MiB > 16 MiB) ShmSurface.
    let (guest_end, mut host_end) = UnixStream::pair().unwrap();
    let width = 2560u32;
    let height = 2048u32;
    let mut shared_mem = Vec::new();
    let mem_bytes = (width as usize) * (height as usize) * 4;
    shared_mem.resize(mem_bytes, 0);
    for px in shared_mem.as_chunks_mut::<4>().0 {
        px[0] = 0x11;
        px[1] = 0x22;
        px[2] = 0x33;
        px[3] = 0xFF;
    }

    let guest_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        run_mock_guest_on_stream(
            guest_end,
            MockGuestScenario::LargeTiledFrame { width, height },
            Some(&mut buf),
        )
        .unwrap()
    });

    let mem = SliceGuestMemory { bytes: shared_mem };
    let mut host_writer = host_end.try_clone().unwrap();
    let records = bridge
        .serve_fen1_stream(&mut host_end, &mut host_writer, &mem)
        .unwrap();
    assert!(records >= 3);
    let report = guest_thread.join().unwrap();
    assert_eq!(report.acks_received, 1);

    drop(bridge);
    let _ = server_thread.join();

    let mut ops: Vec<RecordedWire> = Vec::new();
    while let Ok(item) = rx.try_recv() {
        ops.push(item);
    }
    assert!(ops.iter().any(|m| m.op == control::OP_WINDOW_CREATE));
    assert!(ops.iter().any(|m| m.op == control::OP_WINDOW_SET_TITLE && {
        let p: WindowSetTitlePayload = decode(&m.payload).unwrap();
        p.title == "Peregrinus Test"
    }));
    assert!(ops.iter().any(|m| m.op == control::OP_POPUP_CREATE));
    assert!(ops.iter().any(|m| m.op == control::OP_POPUP_PLACE));
    let slot_sets: Vec<SlotSetPayload> = ops
        .iter()
        .filter(|m| m.op == control::OP_SLOT_SET)
        .map(|m| decode(&m.payload).unwrap())
        .collect();
    // 20 MiB frame must produce >=2 horizontal band slots, each <= MAX_BAND_BYTES (< 16 MiB).
    assert!(slot_sets.len() >= 2, "expected >=2 band SLOT_SETs, got {}", slot_sets.len());
    assert!(ops.iter().any(|m| m.op == control::OP_WINDOW_PRESENT_DAMAGE));
}

#[test]
fn path_a_damage_update_and_input_event_translation() {
    let (client_s, server_s) = UnixStream::pair().unwrap();
    client_s
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    server_s
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();

    let (rx, _ev_tx, server_thread) = spawn_mock_frescod(server_s, 100);
    let fresco = FrescoConn::wrap(client_s).unwrap();
    let mut bridge = FrescoBridge::new(fresco, FrescoBridgeConfig::default());

    let (guest_end, mut host_end) = UnixStream::pair().unwrap();
    let guest_thread = thread::spawn(move || {
        run_mock_guest_on_stream(
            guest_end,
            MockGuestScenario::RgbaAndDamage {
                width: 64,
                height: 64,
            },
            None,
        )
        .unwrap()
    });

    let mem = SliceGuestMemory::default();
    let mut host_writer = host_end.try_clone().unwrap();
    bridge
        .serve_fen1_stream(&mut host_end, &mut host_writer, &mem)
        .unwrap();
    let report = guest_thread.join().unwrap();
    assert_eq!(report.acks_received, 2);

    // Exercise Fresco -> FEN1 event translation into an in-memory buffer.
    bridge.ensure_window(1, 320, 240).unwrap();
    let fresco_id = bridge.fresco_window_id(1).unwrap();
    let now = Instant::now();
    let mut fen_out = Vec::new();
    bridge
        .dispatch_fresco_event(
            fresco_client::Event::Resized {
                window_id: fresco_id,
                width: 400.0,
                height: 300.0,
                scale: 2.0,
                buffer_width: 800,
                buffer_height: 600,
            },
            &mut fen_out,
            now,
        )
        .unwrap();
    bridge
        .dispatch_fresco_event(
            fresco_client::Event::FocusChanged {
                window_id: fresco_id,
                gained: true,
                cause: 2,
            },
            &mut fen_out,
            now,
        )
        .unwrap();
    bridge
        .dispatch_fresco_event(
            fresco_client::Event::Key {
                window_id: fresco_id,
                hid_usage: 0x04,
                pressed: true,
                modifiers: 0x02,
                activation: [0x5A; 16],
                repeat: false,
            },
            &mut fen_out,
            now,
        )
        .unwrap();
    bridge
        .dispatch_fresco_event(
            fresco_client::Event::PointerMotion {
                window_id: fresco_id,
                x: 10.5,
                y: 20.25,
            },
            &mut fen_out,
            now,
        )
        .unwrap();
    bridge
        .dispatch_fresco_event(
            fresco_client::Event::PointerButton {
                window_id: fresco_id,
                x: 5.0,
                y: 6.0,
                button: 1,
                pressed: true,
                modifiers: 0,
                activation: [0; 16],
            },
            &mut fen_out,
            now,
        )
        .unwrap();
    bridge
        .dispatch_fresco_event(
            fresco_client::Event::PointerScroll {
                window_id: fresco_id,
                dx: 0.0,
                dy: -3.0,
                phase: 0,
            },
            &mut fen_out,
            now,
        )
        .unwrap();
    bridge
        .dispatch_fresco_event(
            fresco_client::Event::CloseRequested {
                window_id: fresco_id,
            },
            &mut fen_out,
            now,
        )
        .unwrap();
    assert_eq!(bridge.take_close_requests(), vec![1]);

    let mut cur = Cursor::new(fen_out);
    let mut events = Vec::new();
    while let Some(msg) = HostMessage::read_from(&mut cur).unwrap() {
        events.push(msg);
    }
    assert!(matches!(
        events[0],
        HostMessage::Input(InputEvent::Resize {
            window: 1,
            width: 800,
            height: 600
        })
    ));
    assert!(matches!(
        events[1],
        HostMessage::Input(InputEvent::Focus {
            window: 1,
            focused: true,
            cause: 2
        })
    ));
    assert!(matches!(
        events[2],
        HostMessage::Input(InputEvent::Key {
            window: 1,
            usage: 0x04,
            pressed: true,
            modifiers: 0x02
        })
    ));
    // PointerMotion scaled by 2.0x from Resized.
    assert!(matches!(
        events[3],
        HostMessage::Input(InputEvent::Motion {
            window: 1,
            x,
            y
        }) if (x - 21.0).abs() < 1e-3 && (y - 40.5).abs() < 1e-3
    ));
    assert!(matches!(
        events[5],
        HostMessage::Input(InputEvent::Button {
            window: 1,
            button: 1,
            pressed: true
        })
    ));
    assert!(matches!(
        events[6],
        HostMessage::Input(InputEvent::Scroll { window: 1, dy, .. }) if (dy + 6.0).abs() < 1e-3
    ));

    drop(bridge);
    let _ = server_thread.join();
    let mut saw_region_update = false;
    let mut saw_damage_present = false;
    while let Ok(item) = rx.try_recv() {
        if item.op == control::OP_SLOT_UPDATE_REGION {
            let p: SlotUpdateRegionPayload = decode(&item.payload).unwrap();
            assert_eq!((p.width, p.height), (8, 8));
            saw_region_update = true;
        } else if item.op == control::OP_WINDOW_PRESENT_DAMAGE {
            let p: WindowPresentDamagePayload = decode(&item.payload).unwrap();
            if p.damage.w == 8 && p.damage.h == 8 {
                saw_damage_present = true;
            }
        }
    }
    assert!(saw_region_update, "must emit OP_SLOT_UPDATE_REGION");
    assert!(saw_damage_present, "must emit OP_WINDOW_PRESENT_DAMAGE");
}

#[test]
fn tabula_clipboard_requires_focused_recent_gesture() {
    // Spin up real Tabula server + Fake activation oracle.
    let fake = Fake::default();
    let shared: Arc<TabulaShared> =
        TabulaShared::with_personas(Box::new(fake.clone()), Box::new(Fixed::default()), vec![]);
    let (tab_client_s, tab_server_s) = UnixStream::pair().unwrap();
    let uid = 1001u32;
    thread::spawn(move || {
        let _ = serve_tabula(AqConn::wrap(tab_server_s).unwrap(), uid, shared);
    });
    let tabula_client = TabulaClient::wrap(tab_client_s).unwrap();

    // Separate Tabula reader for verifying what actually landed in Tabula.
    let (f_client_s, f_server_s) = UnixStream::pair().unwrap();
    let fake_reader_shared = fake.clone();
    let _ = f_server_s;
    drop(f_client_s);

    let (fc, fs) = UnixStream::pair().unwrap();
    let (_rx, _ev_tx, server_thread) = spawn_mock_frescod(fs, 20);
    let mut bridge = FrescoBridge::new(FrescoConn::wrap(fc).unwrap(), FrescoBridgeConfig::default());
    bridge.set_tabula(tabula_client);
    bridge.ensure_window(1, 320, 240).unwrap();
    let fresco_id = bridge.fresco_window_id(1).unwrap();
    let mem = SliceGuestMemory::default();
    let t0 = Instant::now();

    // 1. Unsolicited guest CLIPBOARD without focus/gesture -> denied.
    let out = bridge
        .handle_guest_message::<Vec<u8>>(
            GuestMessage::Clipboard {
                window: 1,
                text: "stolen".into(),
            },
            &mem,
            None,
            t0,
        )
        .unwrap();
    assert_eq!(out, Some(ClipboardOutcome::DeniedNoGesture));

    // 2. Focus window + key event with real Fake-minted activation token.
    let token = fake_reader_shared.mint(uid, fresco_protocol::activation::kind::KEY);
    let mut sink = Vec::new();
    bridge
        .dispatch_fresco_event(
            fresco_client::Event::FocusChanged {
                window_id: fresco_id,
                gained: true,
                cause: 2,
            },
            &mut sink,
            t0,
        )
        .unwrap();
    bridge
        .dispatch_fresco_event(
            fresco_client::Event::Key {
                window_id: fresco_id,
                hid_usage: 0x06,
                pressed: true,
                modifiers: 0x01,
                activation: token,
                repeat: false,
            },
            &mut sink,
            t0,
        )
        .unwrap();

    // 3. Expired (>1s) -> denied.
    let expired = bridge
        .handle_guest_message::<Vec<u8>>(
            GuestMessage::Clipboard {
                window: 1,
                text: "late".into(),
            },
            &mem,
            None,
            t0 + Duration::from_millis(1200),
        )
        .unwrap();
    assert_eq!(expired, Some(ClipboardOutcome::DeniedNoGesture));

    // 4. Fresh focused gesture -> forwarded to real Tabula!
    let fresh_token = fake_reader_shared.mint(uid, fresco_protocol::activation::kind::KEY);
    bridge
        .dispatch_fresco_event(
            fresco_client::Event::Key {
                window_id: fresco_id,
                hid_usage: 0x06,
                pressed: true,
                modifiers: 0x01,
                activation: fresh_token,
                repeat: false,
            },
            &mut sink,
            t0,
        )
        .unwrap();
    let ok = bridge
        .handle_guest_message::<Vec<u8>>(
            GuestMessage::Clipboard {
                window: 1,
                text: "hello peregrinus".into(),
            },
            &mem,
            None,
            t0 + Duration::from_millis(50),
        )
        .unwrap();
    assert_eq!(ok, Some(ClipboardOutcome::Forwarded));

    // 5. Paste back via another fresh gesture -> HostClipboard sent to guest.
    let paste_token = fake_reader_shared.mint(uid, fresco_protocol::activation::kind::KEY);
    bridge
        .dispatch_fresco_event(
            fresco_client::Event::Key {
                window_id: fresco_id,
                hid_usage: 0x19,
                pressed: true,
                modifiers: 0x01,
                activation: paste_token,
                repeat: false,
            },
            &mut sink,
            t0,
        )
        .unwrap();
    let mut guest_rx = Vec::new();
    let pasted = bridge
        .paste_from_tabula(1, &mut guest_rx, t0 + Duration::from_millis(60))
        .unwrap();
    assert!(pasted);
    let mut cur = Cursor::new(guest_rx);
    assert_eq!(
        HostMessage::read_from(&mut cur).unwrap(),
        Some(HostMessage::HostClipboard {
            window: 1,
            text: "hello peregrinus".into()
        })
    );

    drop(bridge);
    let _ = server_thread.join();
}

#[test]
fn lyra_audio_bridge_silences_when_denied_and_forwards_when_granted() {
    use std::io::Write;
    struct CollectSink(Vec<i16>);
    impl AudioSink for CollectSink {
        fn write_s16_frames(&mut self, samples: &[i16]) -> Result<usize, BridgeError> {
            self.0.extend_from_slice(samples);
            Ok(samples.len() / 2)
        }
    }

    let payload = [100i16, -100, 200, -200]
        .iter()
        .flat_map(|s| s.to_le_bytes())
        .collect::<Vec<u8>>();

    // Denied: frames dropped/silenced cleanly.
    let (mut g1, h1) = UnixStream::pair().unwrap();
    g1.write_all(&encode_vaud(&VaudRecord::Hello).unwrap()).unwrap();
    g1.write_all(&encode_vaud(&VaudRecord::Data(payload.clone())).unwrap())
        .unwrap();
    drop(g1);
    let mut sink_denied = CollectSink(Vec::new());
    let frames = pump_vaud_stream(h1, false, &mut sink_denied).unwrap();
    assert_eq!(frames, 2);
    assert!(sink_denied.0.is_empty(), "denied audio must not forward samples");

    // Granted: frames delivered.
    let (mut g2, h2) = UnixStream::pair().unwrap();
    g2.write_all(&encode_vaud(&VaudRecord::Hello).unwrap()).unwrap();
    g2.write_all(&encode_vaud(&VaudRecord::Data(payload)).unwrap())
        .unwrap();
    drop(g2);
    let mut sink_granted = CollectSink(Vec::new());
    let frames2 = pump_vaud_stream(h2, true, &mut sink_granted).unwrap();
    assert_eq!(frames2, 2);
    assert_eq!(sink_granted.0, vec![100, -100, 200, -200]);

    let mut sil = SilenceSink::default();
    assert_eq!(sil.write_s16_frames(&[1, 2, 3, 4]).unwrap(), 2);
    assert_eq!(sil.dropped_frames, 2);
}

#[test]
fn monstrator_url_validation_and_roundtrip() {
    assert!(validate_http_url("https://example.org/path?q=1").is_ok());
    assert!(validate_http_url("http://localhost:8080/index.html").is_ok());
    for bad in [
        "",
        "file:///etc/passwd",
        "javascript:alert(1)",
        "ftp://example.org/a",
        "https://",
        "https:///no-host",
        "https://user@evil.org/",
        "https://example.org/\nHost: evil",
        "https://example.org/a\0b",
        "https://example.org/with space",
        "https://evil.com\\@good.com/",
        "https://evil\\bad/",
        "https://:8080/",
        "https://example.org:abc/",
        "https://[]:8080/",
    ] {
        assert!(validate_http_url(bad).is_err(), "must reject {bad:?}");
    }

    let (client_s, mut server_s) = UnixStream::pair().unwrap();
    let srv = thread::spawn(move || {
        use std::io::{BufRead, BufReader, Write};
        let mut line = String::new();
        BufReader::new(&mut server_s).read_line(&mut line).unwrap();
        assert!(line.contains("https://atrium.example/docs"));
        server_s.write_all(b"\"Opened\"\n").unwrap();
    });
    let res = open_url_on_stream(
        client_s,
        "https://atrium.example/docs",
        [9u8; 16],
        Duration::from_secs(2),
    )
    .unwrap();
    assert_eq!(res, Ok(()));
    srv.join().unwrap();
}

#[test]
fn headless_cli_skips_frescod_and_propagates_stdio_write_and_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = PeregrinusManifest::parse(
        r#"
schema = 1
target = "windows-x86_64"
mode = "cli"
entrypoint = "guest/tool.exe"
args = ["--print=hello-cli", "--write=out/result.txt", "--exit=42"]
"#,
    )
    .unwrap();

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut backend = MockCliGuestBackend;
    let code = run_cli_bundle(
        &manifest,
        dir.path(),
        &[],
        &mut backend,
        &mut stdout,
        &mut stderr,
    )
    .unwrap();
    assert_eq!(code, 42);
    assert_eq!(String::from_utf8(stdout).unwrap(), "hello-cli\n");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("out/result.txt")).unwrap(),
        "hello-cli\n"
    );

    // Path traversal in --write must fail closed.
    let err = run_cli_bundle(
        &manifest,
        dir.path(),
        &["--write=../escape.txt".into()],
        &mut backend,
        &mut Vec::new(),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(matches!(err, BridgeError::Invalid(_)));
}

#[test]
fn mock_guest_hid_key_echo_over_socketpair() {
    let (guest_s, mut host_s) = UnixStream::pair().unwrap();
    let h = thread::spawn(move || {
        run_mock_guest_on_stream(guest_s, MockGuestScenario::HidKeyEcho, None).unwrap()
    });
    let _hdr = WindowHeader::read_from(&mut host_s).unwrap();
    assert!(matches!(
        GuestMessage::read_from(&mut host_s).unwrap(),
        Some(GuestMessage::Begin(_))
    ));
    assert!(matches!(
        GuestMessage::read_from(&mut host_s).unwrap(),
        Some(GuestMessage::End { .. })
    ));
    HostMessage::Ack(Ack::Holds {
        window: 1,
        epoch: 1,
        version: 1,
    })
    .write_to(&mut host_s)
    .unwrap();
    // Send HID 'a' (0x04) with Shift (0x02) -> 'A' (0x41).
    HostMessage::Input(InputEvent::Key {
        window: 1,
        usage: 0x04,
        pressed: true,
        modifiers: 0x02,
    })
    .write_to(&mut host_s)
    .unwrap();
    let close = GuestMessage::read_from(&mut host_s).unwrap();
    assert!(matches!(close, Some(GuestMessage::WindowClose { window: 1 })));
    let report = h.join().unwrap();
    assert_eq!(report.echoed_keys, vec![(0x04, 0x41, b'A' as u16)]);
}

#[test]
fn fen1_framing_fails_closed_on_unframed_nested_or_version_mismatch() {
    use peregrinus_wire::{FrameBegin, OpRecord};
    let (client_s, server_s) = UnixStream::pair().unwrap();
    client_s
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    server_s
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let (_rx, _ev_tx, server_thread) = spawn_mock_frescod(server_s, 10);
    let mut bridge = FrescoBridge::new(
        FrescoConn::wrap(client_s).unwrap(),
        FrescoBridgeConfig::default(),
    );
    let mem = SliceGuestMemory::default();
    let now = Instant::now();

    // 1. Unframed OP before BEGIN must fail closed.
    let err = bridge
        .handle_guest_message::<Vec<u8>>(
            GuestMessage::Op(OpRecord {
                op: peregrinus_wire::op::NODE_CLEAR,
                payload: 1u32.to_le_bytes().to_vec(),
            }),
            &mem,
            None,
            now,
        )
        .unwrap_err();
    assert!(matches!(err, BridgeError::Invalid(_)));

    // 2. END without BEGIN must fail closed.
    let err = bridge
        .handle_guest_message::<Vec<u8>>(GuestMessage::End { version: 1 }, &mem, None, now)
        .unwrap_err();
    assert!(matches!(err, BridgeError::Invalid(_)));

    // 3. Nested BEGIN must fail closed.
    let begin = FrameBegin {
        window: 1,
        epoch: 1,
        base: 0,
        version: 5,
        width: 64,
        height: 64,
        features: 0,
    };
    bridge
        .handle_guest_message::<Vec<u8>>(GuestMessage::Begin(begin), &mem, None, now)
        .unwrap();
    let err = bridge
        .handle_guest_message::<Vec<u8>>(GuestMessage::Begin(begin), &mem, None, now)
        .unwrap_err();
    assert!(matches!(err, BridgeError::Invalid(_)));

    // 4. END with mismatched version must fail closed (and close the active frame).
    let err = bridge
        .handle_guest_message::<Vec<u8>>(GuestMessage::End { version: 6 }, &mem, None, now)
        .unwrap_err();
    assert!(matches!(err, BridgeError::Invalid(_)));

    drop(bridge);
    let _ = server_thread.join();
}

#[test]
fn key_event_translates_hid_to_evdev_only_when_configured() {
    let now = Instant::now();

    // 1. Default (translate_hid_to_evdev = false): HID 0x0004 stays 0x0004.
    let (c1, s1) = UnixStream::pair().unwrap();
    let (_rx1, _ev1, t1) = spawn_mock_frescod(s1, 10);
    let mut b_hid = FrescoBridge::new(
        FrescoConn::wrap(c1).unwrap(),
        FrescoBridgeConfig::default(),
    );
    assert!(!FrescoBridgeConfig::default().translate_hid_to_evdev);
    let fwin1 = b_hid.ensure_window(1, 320, 240).unwrap();
    let mut out_hid = Vec::new();
    b_hid
        .dispatch_fresco_event(
            fresco_client::Event::Key {
                window_id: fwin1,
                hid_usage: 0x0004,
                pressed: true,
                modifiers: 0x02,
                activation: [0; 16],
                repeat: false,
            },
            &mut out_hid,
            now,
        )
        .unwrap();
    let msg_hid = HostMessage::read_from(&mut Cursor::new(out_hid))
        .unwrap()
        .unwrap();
    assert_eq!(
        msg_hid,
        HostMessage::Input(InputEvent::Key {
            window: 1,
            usage: 0x0004,
            pressed: true,
            modifiers: 0x02,
        })
    );
    drop(b_hid);
    let _ = t1.join();

    // 2. WindowsX86_64 config (translate_hid_to_evdev = true): HID 0x0004 ('A') -> evdev 30;
    //    unmapped HID usage is ignored without writing a key event.
    let (c2, s2) = UnixStream::pair().unwrap();
    let (_rx2, _ev2, t2) = spawn_mock_frescod(s2, 10);
    let mut b_evdev = FrescoBridge::new(
        FrescoConn::wrap(c2).unwrap(),
        FrescoBridgeConfig {
            translate_hid_to_evdev: true,
            ..Default::default()
        },
    );
    let fwin2 = b_evdev.ensure_window(1, 320, 240).unwrap();
    let mut out_evdev = Vec::new();
    b_evdev
        .dispatch_fresco_event(
            fresco_client::Event::Key {
                window_id: fwin2,
                hid_usage: 0x0004,
                pressed: true,
                modifiers: 0x02,
                activation: [0; 16],
                repeat: false,
            },
            &mut out_evdev,
            now,
        )
        .unwrap();
    b_evdev
        .dispatch_fresco_event(
            fresco_client::Event::Key {
                window_id: fwin2,
                hid_usage: 0xFFFF,
                pressed: true,
                modifiers: 0,
                activation: [0; 16],
                repeat: false,
            },
            &mut out_evdev,
            now,
        )
        .unwrap();
    let mut cur = Cursor::new(out_evdev);
    let msg_evdev = HostMessage::read_from(&mut cur).unwrap().unwrap();
    assert_eq!(
        msg_evdev,
        HostMessage::Input(InputEvent::Key {
            window: 1,
            usage: 30,
            pressed: true,
            modifiers: 0x02,
        })
    );
    assert!(HostMessage::read_from(&mut cur).unwrap().is_none());
    drop(b_evdev);
    let _ = t2.join();
}

#[allow(dead_code)]
fn _unused_silence_check(_m: HashMap<u32, u32>) {
    let _ = (
        InputKeyEvent {
            window_id: 1,
            hid_usage: 4,
            pressed: true,
            modifiers: 0,
            activation: [0; 16],
            repeat: false,
        },
        InputPointerMotionEvent {
            window_id: 1,
            x: 0.0,
            y: 0.0,
        },
        InputPointerButtonEvent {
            window_id: 1,
            x: 0.0,
            y: 0.0,
            button: 1,
            pressed: true,
            modifiers: 0,
            activation: [0; 16],
        },
        InputPointerScrollEvent {
            window_id: 1,
            dx: 0.0,
            dy: 0.0,
            phase: 0,
        },
        WindowFocusChangedEvent {
            window_id: 1,
            gained: true,
            cause: 0,
        },
        WindowCloseRequestedEvent { window_id: 1 },
        WindowResizedEvent {
            window_id: 1,
            width: 1.0,
            height: 1.0,
            scale_milli: 1000,
            buffer_width: 1,
            buffer_height: 1,
        },
        PopupPlacedEvent {
            window_id: 1,
            x: 0.0,
            y: 0.0,
            width: 1.0,
            height: 1.0,
            side: 0,
        },
    );
}

#[test]
fn zero_copy_shm_slot_double_and_triple_buffer_with_ev_slot_released() {
    use std::io::{Read, Seek, SeekFrom};

    let (client_s, server_s) = UnixStream::pair().unwrap();
    client_s
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    server_s
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    let (tx, rx) = mpsc::channel::<(SlotSetShmPayload, Vec<u8>)>();
    let (all_ops_tx, all_ops_rx) = mpsc::channel::<u16>();
    let server_thread = thread::spawn(move || {
        let mut conn = AqConn::wrap(server_s).unwrap();
        let mut next_win = 10u32;
        loop {
            match conn.recv_message() {
                Ok(msg) => {
                    let _ = all_ops_tx.send(msg.op);
                    match msg.op {
                        control::OP_WINDOW_CREATE => {
                            let id = next_win;
                            next_win += 1;
                            let reply = encode(&WindowCreateReply {
                                window_id: id,
                                scale_milli: 1000,
                            })
                            .unwrap();
                            let _ = conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &reply);
                        }
                        control::OP_SLOT_SET_SHM => {
                            let p: SlotSetShmPayload = decode(&msg.payload).unwrap();
                            let fds = conn.take_fds(1).expect("OP_SLOT_SET_SHM must pass 1 fd");
                            assert_eq!(fds.len(), 1);
                            let mut file = std::fs::File::from(fds.into_iter().next().unwrap());
                            let meta_len = file.metadata().unwrap().len();
                            assert_eq!(meta_len, p.byte_len);
                            file.seek(SeekFrom::Start(0)).unwrap();
                            let mut buf = vec![0u8; p.byte_len as usize];
                            file.read_exact(&mut buf).unwrap();
                            let _ = tx.send((p.clone(), buf));
                            // Immediately release buffer 0 & 1 once read so producer can reuse ring.
                            if p.seq == 1 || p.seq == 2 {
                                let rel = SlotReleasedEvent {
                                    window_id: u32::from(msg.flags),
                                    slot_id: p.slot_id,
                                    buffer_index: p.buffer_index,
                                    seq: p.seq,
                                };
                                let _ = conn.send_message(
                                    CLASS_DISPLAY,
                                    control::EV_SLOT_RELEASED,
                                    flag::ASYNC_EVENT,
                                    &encode(&rel).unwrap(),
                                );
                            }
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

    let fresco = FrescoConn::wrap(client_s).unwrap();
    let mut bridge = FrescoBridge::new(fresco, FrescoBridgeConfig::default());
    bridge.set_shm_slots(true, MIN_RING_BUFFERS);

    let (width, height) = (16u32, 16u32);
    let frame_bytes = (width * height * 4) as usize;
    let f1 = vec![0xA1u8; frame_bytes];
    let f2 = vec![0xB2u8; frame_bytes];
    bridge
        .upload_rgba_surface(1, 7, width, height, f1.clone(), None)
        .unwrap();
    bridge
        .upload_rgba_surface(1, 7, width, height, f2.clone(), None)
        .unwrap();
    // Both buffers (0 and 1) are now in-flight: a 3rd write MUST refuse before EV_SLOT_RELEASED!
    assert_eq!(bridge.shm_ring_in_flight(1, 7), Some(2));
    assert_eq!(bridge.shm_ring_bytes(1, 7), Some(frame_bytes as u64 * 2));
    assert_eq!(bridge.texture_used_bytes(), frame_bytes as u64 * 2);
    let busy = bridge
        .upload_rgba_surface(1, 7, width, height, vec![0xC3u8; frame_bytes], None)
        .unwrap_err();
    assert!(matches!(busy, BridgeError::Invalid(_)));

    // Receive EV_SLOT_RELEASED from server (bounded wait) -> frees both buffers for reuse!
    let mut out_buf = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut ev_count = 0usize;
    while Instant::now() < deadline && bridge.shm_ring_in_flight(1, 7) != Some(0) {
        let n = bridge.poll_fresco_events(&mut out_buf, Instant::now()).unwrap();
        ev_count += n;
        if n == 0 {
            thread::sleep(Duration::from_millis(5));
        }
    }
    assert_eq!(ev_count, 2);
    assert_eq!(bridge.shm_ring_in_flight(1, 7), Some(0));

    // 3rd frame now succeeds reusing buffer 0 cleanly without CAS upload_blob!
    let f3 = vec![0xD4u8; frame_bytes];
    bridge
        .upload_rgba_surface(1, 7, width, height, f3.clone(), None)
        .unwrap();
    assert_eq!(bridge.shm_ring_in_flight(1, 7), Some(1));

    drop(bridge);
    let _ = server_thread.join();

    let received: Vec<_> = rx.try_iter().collect();
    assert_eq!(received.len(), 3);
    assert_eq!((received[0].0.buffer_index, received[0].0.seq), (0, 1));
    assert_eq!(received[0].1, f1);
    assert_eq!((received[1].0.buffer_index, received[1].0.seq), (1, 2));
    assert_eq!(received[1].1, f2);
    assert_eq!((received[2].0.buffer_index, received[2].0.seq), (0, 3));
    assert_eq!(received[2].1, f3);

    // Must never invoke CAS OP_SLOT_SET when OP_SLOT_SET_SHM is active.
    let ops: Vec<u16> = all_ops_rx.try_iter().collect();
    assert!(ops.contains(&control::OP_SLOT_SET_SHM));
    assert!(!ops.contains(&control::OP_SLOT_SET));
}

#[test]
fn shm_slot_ring_adversarial_seals_bounds_budget_and_forged_release() {
    // 1. F_SEAL_* metadata validation fails closed on missing/partial seals or mismatched size.
    assert!(validate_shm_fd_metadata(4096, 4096, REQUIRED_SHM_SEALS).is_ok());
    assert!(validate_shm_fd_metadata(4096, 4096, 0).is_err());
    assert!(validate_shm_fd_metadata(4096, 4096, SHM_SEAL_SHRINK | SHM_SEAL_GROW).is_err());
    assert!(validate_shm_fd_metadata(4095, 4096, REQUIRED_SHM_SEALS).is_err());
    assert!(validate_shm_fd_metadata(0, 0, REQUIRED_SHM_SEALS).is_err());
    assert!(validate_shm_fd_metadata(MAX_TEXTURE_BYTES + 4, MAX_TEXTURE_BYTES + 4, REQUIRED_SHM_SEALS).is_err());

    // 2. SealedShmBuffer::create produces a non-empty mmap'd buffer with REQUIRED_SHM_SEALS.
    let mut b = SealedShmBuffer::create(4096).unwrap();
    assert_eq!(b.seals() & REQUIRED_SHM_SEALS, REQUIRED_SHM_SEALS);
    b.as_mut_slice()[0] = 0x5A;
    assert_eq!(b.as_slice()[0], 0x5A);

    // 3. Budget accounting covers ALL buffers in double/triple rings (`<= 96 MiB`).
    let mut budget = TextureBudget::new();
    // 4096 x 2560 x 4 = 40 MiB/frame; triple buffer = 120 MiB > 96 MiB -> refused!
    assert!(matches!(
        ShmSlotRing::allocate(&mut budget, 1, 1, 1, 1, 4096, 2560, MAX_RING_BUFFERS),
        Err(BridgeError::TextureBudgetExceeded { .. })
    ));
    assert_eq!(budget.used_bytes(), 0);
    // Double buffer 4096 x 2560 (80 MiB total) fits; adding another 20 MiB fails closed.
    let mut ring = ShmSlotRing::allocate(&mut budget, 1, 1, 1, 1, 4096, 2560, MIN_RING_BUFFERS).unwrap();
    assert_eq!(budget.used_bytes(), 80 * 1024 * 1024);
    assert!(matches!(
        ShmSlotRing::allocate(&mut budget, 2, 1, 2, 2, 2560, 2048, MIN_RING_BUFFERS),
        Err(BridgeError::TextureBudgetExceeded { .. })
    ));

    // 4. Forged / wrong-seq / out-of-range EV_SLOT_RELEASED cannot clear in-flight slot.
    let frame = vec![0u8; 4096 * 2560 * 4];
    let (bi, seq, _) = ring.write_next(&frame).unwrap();
    assert!(!ring.on_released(bi, seq + 99));
    assert!(!ring.on_released(99, seq));
    assert_eq!(ring.in_flight_count(), 1);
    assert!(ring.on_released(bi, seq));
    assert_eq!(ring.in_flight_count(), 0);

    // 5. Failed OP_SLOT_SET_SHM IPC rolls back `in_flight` so buffers do not leak.
    let (client_s, server_s) = UnixStream::pair().unwrap();
    let srv = thread::spawn(move || {
        let mut conn = AqConn::wrap(server_s).unwrap();
        if let Ok(msg) = conn.recv_message() {
            if msg.op == control::OP_WINDOW_CREATE {
                let reply = encode(&WindowCreateReply {
                    window_id: 22,
                    scale_milli: 1000,
                })
                .unwrap();
                let _ = conn.send_message(CLASS_DISPLAY, msg.op, flag::IS_RESPONSE, &reply);
            }
        }
        drop(conn); // Close socket before receiving OP_SLOT_SET_SHM -> triggers BrokenPipe on send/end.
    });
    let mut b_err = FrescoBridge::new(
        FrescoConn::wrap(client_s).unwrap(),
        FrescoBridgeConfig::default(),
    );
    b_err.set_shm_slots(true, MIN_RING_BUFFERS);
    b_err.ensure_window(1, 16, 16).unwrap();
    let _ = srv.join();
    let err = b_err
        .upload_rgba_surface(1, 7, 16, 16, vec![0u8; 16 * 16 * 4], None)
        .unwrap_err();
    assert!(matches!(err, BridgeError::Io(_)));
    assert_eq!(b_err.shm_ring_in_flight(1, 7), Some(0));
}
