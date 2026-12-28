use std::io::Cursor as IoCursor;

use peregrinus_wire::{
    app_menu_flags, appearance_scheme, clipboard_record_decode, clipboard_record_encode,
    cursor_hint, fill_rule, fill_verb, focus_cause, font_close_decode, group_flags, op,
    pointer_lock_decode, popup_align, popup_close_decode, popup_dismiss, popup_side, read_record,
    rumble_decode, tag, try_read_record, write_record, Ack, AppMenuItem, AppMenuMessage,
    AppMenuPicked, AppMenuSection, Appearance, Cursor, FillPaint, FontOpen, FontReply, FrameBegin,
    GradientStop, GuestMessage, GuestSgSeg, HostMessage, InputEvent, MeshTri, OpRecord, PadState,
    PixelFormat, PopupEvent, PopupOpen, PopupPlace, Record, RecordDecoder, SceneOp, ShmSurfaceDesc,
    TextMeasure, TextMeasureReply, WindowHeader, WireError, APPEARANCE_LEN, APP_MENU_PICKED_LEN,
    FEATURE_APPEARANCE, FEATURE_APP_MENU, FEATURE_GPU_RESOURCE, FEATURE_MESH_VIEW, FEATURE_POPUPS,
    FEATURE_SCENE_V2, FEATURE_SHM_SURFACE, FONT_CLOSE_LEN, FONT_REPLY_LEN,
    MAX_APP_MENU_ITEMS, MAX_APP_MENU_LABEL_BYTES, MAX_APP_MENU_NAME_BYTES,
    MAX_APP_MENU_SECTIONS, MAX_APP_MENU_TITLE_BYTES, MAX_CLIPBOARD_BYTES, MAX_FILL_POINTS,
    MAX_FILL_STOPS, MAX_FILL_VERBS, MAX_FONT_NAME_BYTES, MAX_MESH_TRIANGLES, MAX_RECORD_BYTES,
    MAX_SG_SEGMENTS, MAX_SURFACE_DIM, MAX_TEXT_RUN_BYTES, POPUP_CLOSE_LEN, POPUP_EVENT_LEN,
    POPUP_OPEN_LEN, POPUP_PLACE_LEN, TEXT_MEASURE_REPLY_LEN, WINDOW_HEADER_LEN, WINDOW_MAGIC,
};

#[test]
fn window_header_roundtrip_and_negative() {
    let hdr = WindowHeader {
        window: 42,
        epoch: 0x0102_0304_0506_0708,
    };
    let mut buf = Vec::new();
    hdr.write_to(&mut buf).unwrap();
    assert_eq!(buf.len(), WINDOW_HEADER_LEN);
    assert_eq!(&buf[0..4], &WINDOW_MAGIC.to_le_bytes());
    let decoded = WindowHeader::read_from(&mut IoCursor::new(&buf)).unwrap();
    assert_eq!(decoded, hdr);

    let mut bad_magic = buf.clone();
    bad_magic[0] = b'X';
    assert!(matches!(
        WindowHeader::decode(&bad_magic),
        Err(WireError::InvalidMagic(_))
    ));
    assert!(matches!(
        WindowHeader::decode(&buf[..12]),
        Err(WireError::LengthMismatch { .. })
    ));
}

#[test]
fn framing_rejects_oversized_and_zero_length_before_allocation() {
    // Oversized > 16 MiB frame in raw stream (only 5 bytes supplied, no 16 MiB body!).
    let mut bad_stream = Vec::new();
    bad_stream.extend_from_slice(&((MAX_RECORD_BYTES as u32) + 1).to_le_bytes());
    bad_stream.push(tag::BLOB);
    let err = try_read_record(&mut IoCursor::new(&bad_stream)).unwrap_err();
    assert!(matches!(err, WireError::RecordLength(_)));

    // Zero-length record in raw stream.
    let zero_stream = 0u32.to_le_bytes();
    let err = read_record(&mut IoCursor::new(&zero_stream)).unwrap_err();
    assert!(matches!(err, WireError::RecordLength(0)));

    // Clean EOF on empty stream returns Ok(None).
    assert!(try_read_record(&mut IoCursor::new(&[])).unwrap().is_none());

    // Partial 2-byte header returns IO error.
    assert!(matches!(
        try_read_record(&mut IoCursor::new(&[1, 0])),
        Err(WireError::Io(_))
    ));

    // Record::new rejects oversized body.
    let too_big = vec![0u8; MAX_RECORD_BYTES]; // 1 + MAX_RECORD_BYTES > MAX_RECORD_BYTES
    assert!(matches!(
        Record::new(tag::BLOB, too_big),
        Err(WireError::RecordLength(_))
    ));

    // RecordDecoder rejects oversized length immediately without buffering.
    let mut dec = RecordDecoder::new();
    let err = dec.push(&bad_stream).unwrap_err();
    assert!(matches!(err, WireError::RecordLength(_)));
    assert_eq!(dec.buffered_len(), 0);
}

#[test]
fn incremental_decoder_handles_split_chunks() {
    let msg1 = GuestMessage::Begin(FrameBegin {
        window: 1,
        epoch: 2,
        base: 0,
        version: 3,
        width: 800,
        height: 600,
        features: FEATURE_MESH_VIEW | FEATURE_SHM_SURFACE,
    });
    let msg2 = GuestMessage::End { version: 3 };
    let mut wire = Vec::new();
    msg1.write_to(&mut wire).unwrap();
    msg2.write_to(&mut wire).unwrap();

    let mut dec = RecordDecoder::new();
    let mut decoded = Vec::new();
    for chunk in wire.chunks(3) {
        for rec in dec.push(chunk).unwrap() {
            decoded.push(GuestMessage::decode_record(rec).unwrap());
        }
    }
    assert_eq!(decoded, vec![msg1, msg2]);
}

#[test]
fn guest_messages_full_roundtrip() {
    let mut stream = Vec::new();
    let msgs = vec![
        GuestMessage::Begin(FrameBegin {
            window: 7,
            epoch: 11,
            base: 100,
            version: 12,
            width: 1280,
            height: 720,
            features: FEATURE_SHM_SURFACE,
        }),
        GuestMessage::Op(
            SceneOp::NodeSetRect {
                node_id: 1,
                z: -5,
                x: 10,
                y: 20,
                width: 100,
                height: 50,
                rgba: [1, 2, 3, 255],
            }
            .to_op_record()
            .unwrap(),
        ),
        GuestMessage::Op(
            SceneOp::SlotUpdateRegion {
                slot_id: 3,
                x: 0,
                y: 0,
                width: 2,
                height: 2,
                format: PixelFormat::Rgba8,
                pixels: vec![0xAA; 16],
            }
            .to_op_record()
            .unwrap(),
        ),
        GuestMessage::Op(OpRecord {
            op: 0x1234,
            payload: vec![9, 8, 7],
        }),
        GuestMessage::Blob(vec![0xDE, 0xAD, 0xBE, 0xEF]),
        GuestMessage::ShmSurface(ShmSurfaceDesc {
            slot_id: 4,
            width: 16,
            height: 4,
            stride: 64,
            format: PixelFormat::Bgra8,
            dmg_x: 2,
            dmg_y: 1,
            dmg_w: 8,
            dmg_h: 2,
            segments: vec![
                GuestSgSeg {
                    gpa: 0x10000,
                    len: 128,
                },
                GuestSgSeg {
                    gpa: 0x20000,
                    len: 128,
                },
            ],
        }),
        GuestMessage::WindowClose { window: 7 },
        GuestMessage::Clipboard {
            window: 7,
            text: "héllo atrium".to_owned(),
        },
        GuestMessage::Cursor(Cursor {
            window: 7,
            hint: cursor_hint::IBEAM,
            w: 2,
            h: 2,
            hot: (1, 1),
            pixels: vec![0xFF; 16],
        }),
        GuestMessage::PointerLock {
            window: 7,
            on: true,
        },
        GuestMessage::Rumble {
            pad: 2,
            low: 0x1234,
            high: 0xABCD,
        },
        GuestMessage::End { version: 12 },
    ];

    for m in &msgs {
        m.write_to(&mut stream).unwrap();
    }

    let mut cur = IoCursor::new(&stream);
    let mut got = Vec::new();
    while let Some(m) = GuestMessage::read_from(&mut cur).unwrap() {
        got.push(m);
    }
    assert_eq!(got, msgs);
}

#[test]
fn begin_legacy_36_byte_and_invalid_dims() {
    let mut legacy = Vec::with_capacity(36);
    legacy.extend_from_slice(&1u32.to_le_bytes());
    legacy.extend_from_slice(&2u64.to_le_bytes());
    legacy.extend_from_slice(&3u64.to_le_bytes());
    legacy.extend_from_slice(&4u64.to_le_bytes());
    legacy.extend_from_slice(&640u32.to_le_bytes());
    legacy.extend_from_slice(&480u32.to_le_bytes());
    let fb = FrameBegin::decode(&legacy).unwrap();
    assert_eq!(fb.features, 0);
    assert_eq!((fb.width, fb.height), (640, 480));

    let mut zero_w = legacy.clone();
    zero_w[28..32].copy_from_slice(&0u32.to_le_bytes());
    assert!(FrameBegin::decode(&zero_w).is_err());

    let mut huge_h = legacy;
    huge_h[32..36].copy_from_slice(&(MAX_SURFACE_DIM + 1).to_le_bytes());
    assert!(FrameBegin::decode(&huge_h).is_err());
}

#[test]
fn clipboard_validation_rejects_nul_oversize_and_invalid_utf8() {
    let ok = clipboard_record_encode(5, "hello").unwrap();
    assert_eq!(clipboard_record_decode(&ok).unwrap(), (5, "hello"));

    // NUL byte inside clipboard text.
    let mut nul = 5u32.to_le_bytes().to_vec();
    nul.extend_from_slice(b"abc\0def");
    assert!(matches!(
        clipboard_record_decode(&nul),
        Err(WireError::InvalidField(_))
    ));
    assert!(clipboard_record_encode(5, "abc\0").is_err());

    // Invalid UTF-8.
    let mut bad_utf8 = 5u32.to_le_bytes().to_vec();
    bad_utf8.extend_from_slice(&[0xFF, 0xFE]);
    assert!(matches!(
        clipboard_record_decode(&bad_utf8),
        Err(WireError::InvalidUtf8)
    ));

    // > 1 MiB.
    let mut big = 5u32.to_le_bytes().to_vec();
    big.resize(4 + MAX_CLIPBOARD_BYTES + 1, b'a');
    assert!(matches!(
        clipboard_record_decode(&big),
        Err(WireError::InvalidField(_))
    ));
}

#[test]
fn cursor_validation_checks_hotspot_dims_overflow_and_hint() {
    let mk = |hint: u8, w: u16, h: u16, hx: u16, hy: u16, px_len: usize| {
        let mut b = 1u32.to_le_bytes().to_vec();
        b.push(hint);
        for v in [w, h, hx, hy] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.resize(b.len() + px_len, 0x11);
        b
    };

    // Valid hidden 0x0 cursor.
    let hidden = Cursor::decode(&mk(cursor_hint::CUSTOM, 0, 0, 0, 0, 0)).unwrap();
    assert_eq!((hidden.w, hidden.h), (0, 0));

    // Hidden cursor with non-zero hotspot fails.
    assert!(Cursor::decode(&mk(0, 0, 0, 1, 0, 0)).is_err());
    // hot_x >= w fails.
    assert!(Cursor::decode(&mk(0, 4, 4, 4, 0, 64)).is_err());
    // hot_y >= h fails.
    assert!(Cursor::decode(&mk(0, 4, 4, 0, 4, 64)).is_err());
    // One empty side fails.
    assert!(Cursor::decode(&mk(0, 4, 0, 0, 0, 0)).is_err());
    // > 256 side fails.
    assert!(Cursor::decode(&mk(0, 257, 1, 0, 0, 257 * 4)).is_err());
    // Pixel buffer mismatch fails.
    assert!(Cursor::decode(&mk(0, 2, 2, 0, 0, 12)).is_err());
    // Bad hint fails.
    assert!(Cursor::decode(&mk(cursor_hint::LAST + 1, 1, 1, 0, 0, 4)).is_err());
}

#[test]
fn scene_op_overflow_and_hostile_checks() {
    // w * h * 4 overflow in SLOT_UPDATE_REGION (without allocating!).
    let mut overflow_region = Vec::new();
    overflow_region.extend_from_slice(&op::SLOT_UPDATE_REGION.to_le_bytes());
    overflow_region.extend_from_slice(&1u32.to_le_bytes()); // slot_id
    overflow_region.extend_from_slice(&0u32.to_le_bytes()); // x
    overflow_region.extend_from_slice(&0u32.to_le_bytes()); // y
    overflow_region.extend_from_slice(&u32::MAX.to_le_bytes()); // width
    overflow_region.extend_from_slice(&u32::MAX.to_le_bytes()); // height
    overflow_region.push(PixelFormat::Rgba8 as u8);
    overflow_region.extend_from_slice(&4u32.to_le_bytes()); // plen
    overflow_region.extend_from_slice(&[0u8; 4]);
    assert!(matches!(
        SceneOp::decode(&overflow_region),
        Err(WireError::Overflow(_))
    ));

    // Mesh with NaN coordinate fails.
    let bad_mesh = SceneOp::NodeSetMesh {
        node_id: 1,
        z: 0,
        triangles: vec![MeshTri {
            x0: f32::NAN,
            y0: 0.0,
            x1: 1.0,
            y1: 0.0,
            x2: 0.0,
            y2: 1.0,
            rgba: [255; 4],
        }],
    };
    assert!(bad_mesh.encode().is_err());

    // Mesh header claiming > MAX_MESH_TRIANGLES rejected before vec allocation.
    let mut huge_mesh = Vec::new();
    huge_mesh.extend_from_slice(&op::NODE_SET_MESH.to_le_bytes());
    huge_mesh.extend_from_slice(&1u32.to_le_bytes());
    huge_mesh.extend_from_slice(&0i32.to_le_bytes());
    huge_mesh.extend_from_slice(&((MAX_MESH_TRIANGLES as u32) + 1).to_le_bytes());
    assert!(SceneOp::decode(&huge_mesh).is_err());
}

#[test]
fn shm_surface_negative_bounds() {
    let valid = ShmSurfaceDesc {
        slot_id: 1,
        width: 16,
        height: 4,
        stride: 64,
        format: PixelFormat::Xrgb8,
        dmg_x: 0,
        dmg_y: 0,
        dmg_w: 16,
        dmg_h: 4,
        segments: vec![GuestSgSeg {
            gpa: 0x1000,
            len: 256,
        }],
    };
    assert_eq!(valid.validate().unwrap(), 256);

    // Damage rect outside surface.
    let mut bad = valid.clone();
    bad.dmg_x = 10;
    bad.dmg_w = 8;
    assert!(bad.validate().is_err());

    // GPA + len overflow.
    let mut gpa_ovf = valid.clone();
    gpa_ovf.segments = vec![GuestSgSeg {
        gpa: u64::MAX - 10,
        len: 256,
    }];
    assert!(gpa_ovf.validate().is_err());

    // Decode header claiming > MAX_SG_SEGMENTS rejected before allocating Vec.
    let mut raw = valid.encode().unwrap();
    let bad_nseg = (MAX_SG_SEGMENTS as u32) + 1;
    raw[36..40].copy_from_slice(&bad_nseg.to_le_bytes());
    assert!(ShmSurfaceDesc::decode(&raw).is_err());
}

#[test]
fn host_messages_ack_input_and_negative_cases() {
    let msgs = vec![
        HostMessage::Ack(Ack::Holds {
            window: 1,
            epoch: 2,
            version: 3,
        }),
        HostMessage::Ack(Ack::Whole { window: 9 }),
        HostMessage::Input(InputEvent::Key {
            window: 1,
            usage: 0x04,
            pressed: true,
            modifiers: 0x02,
        }),
        HostMessage::Input(InputEvent::Motion {
            window: 1,
            x: 12.5,
            y: 34.25,
        }),
        HostMessage::Input(InputEvent::Button {
            window: 1,
            button: 1,
            pressed: false,
        }),
        HostMessage::Input(InputEvent::Scroll {
            window: 1,
            dx: 0.0,
            dy: -15.0,
        }),
        HostMessage::Input(InputEvent::Focus {
            window: 1,
            focused: true,
            cause: focus_cause::UNKNOWN,
        }),
        HostMessage::Input(InputEvent::Resize {
            window: 1,
            width: 1920,
            height: 1080,
        }),
        HostMessage::Input(InputEvent::RelMotion {
            window: 1,
            dx: -2.5,
            dy: 3.0,
        }),
        HostMessage::Input(InputEvent::Pad {
            window: 1,
            pad: PadState {
                index: 3,
                connected: true,
                buttons: 0xF00F,
                lt: 10,
                rt: 250,
                lx: -32768,
                ly: 32767,
                rx: 123,
                ry: -456,
            },
        }),
        HostMessage::HostClipboard {
            window: 1,
            text: "pasted".to_owned(),
        },
    ];

    let mut stream = Vec::new();
    for m in &msgs {
        m.write_to(&mut stream).unwrap();
    }
    let mut cur = IoCursor::new(&stream);
    let mut got = Vec::new();
    while let Some(m) = HostMessage::read_from(&mut cur).unwrap() {
        got.push(m);
    }
    assert_eq!(got, msgs);

    // Negative controls.
    assert!(pointer_lock_decode(&[1, 0, 0, 0, 2]).is_err());
    assert!(rumble_decode(&[4, 0, 0, 0, 0]).is_err());
    assert!(Ack::decode(&[9; 21]).is_err());
    assert!(Ack::decode(&[1; 20]).is_err());
    assert!(InputEvent::decode(&[99, 0, 0, 0, 0]).is_err());
    assert!(InputEvent::Motion {
        window: 1,
        x: f32::NAN,
        y: 0.0
    }
    .encode()
    .is_err());
    assert!(InputEvent::Resize {
        window: 1,
        width: MAX_SURFACE_DIM + 1,
        height: 100
    }
    .encode()
    .is_err());

    // Unknown tag on stream.
    let mut unknown = Vec::new();
    write_record(&mut unknown, 0xEE, &[1, 2]).unwrap();
    assert!(matches!(
        GuestMessage::read_from(&mut IoCursor::new(&unknown)),
        Err(WireError::UnknownTag(0xEE))
    ));
    assert!(matches!(
        HostMessage::read_from(&mut IoCursor::new(&unknown)),
        Err(WireError::UnknownTag(0xEE))
    ));
}

#[test]
fn feature_bits_and_xbgr8_roundtrip() {
    let all_features = FEATURE_MESH_VIEW
        | FEATURE_SHM_SURFACE
        | FEATURE_GPU_RESOURCE
        | FEATURE_SCENE_V2
        | FEATURE_APPEARANCE
        | FEATURE_APP_MENU
        | FEATURE_POPUPS;
    assert_eq!(all_features, 0x7F);

    let fb = FrameBegin {
        window: 3,
        epoch: 10,
        base: 0,
        version: 1,
        width: 1024,
        height: 768,
        features: all_features,
    };
    let enc = fb.encode();
    assert_eq!(enc.len(), 40);
    assert_eq!(FrameBegin::decode(&enc).unwrap(), fb);

    assert_eq!(PixelFormat::from_u8(4), Some(PixelFormat::Xbgr8));
    assert_eq!(PixelFormat::from_u8(5), None);

    let shm = ShmSurfaceDesc {
        slot_id: 9,
        width: 8,
        height: 2,
        stride: 32,
        format: PixelFormat::Xbgr8,
        dmg_x: 0,
        dmg_y: 0,
        dmg_w: 8,
        dmg_h: 2,
        segments: vec![GuestSgSeg {
            gpa: 0x4000,
            len: 64,
        }],
    };
    assert_eq!(ShmSurfaceDesc::decode(&shm.encode().unwrap()).unwrap(), shm);

    let blob_op = SceneOp::SlotSetBlob {
        slot_id: 1,
        width: 4,
        height: 4,
        format: PixelFormat::Xbgr8,
        sha256: [0x55; 32],
    };
    assert_eq!(
        SceneOp::decode(&blob_op.encode().unwrap()).unwrap(),
        blob_op
    );

    let upd_op = SceneOp::SlotUpdateRegion {
        slot_id: 1,
        x: 0,
        y: 0,
        width: 1,
        height: 1,
        format: PixelFormat::Xbgr8,
        pixels: vec![10, 20, 30, 0xFF],
    };
    assert_eq!(SceneOp::decode(&upd_op.encode().unwrap()).unwrap(), upd_op);
}

#[test]
fn scene_op_v2_all_roundtrip() {
    let ops = vec![
        (
            SceneOp::NodeSetRectRounded {
                node_id: 10,
                z: -3,
                x: 12.5,
                y: 24.0,
                w: 120.0,
                h: 32.0,
                radius: 6.0,
                rgba: [0x22, 0x44, 0x66, 0xFF],
            },
            Some(34usize),
        ),
        (
            SceneOp::NodeSetGroup {
                node_id: 20,
                parent: None,
                order: 0,
                transform: [1.0, 0.0, 0.0, 1.0, 10.0, -5.0],
                clip: None,
                opacity: 1.0,
                flags: 0,
            },
            Some(64usize),
        ),
        (
            SceneOp::NodeSetGroup {
                node_id: 21,
                parent: Some(20),
                order: 5,
                transform: [2.0, 0.0, 0.0, 2.0, -100.0, 250.5],
                clip: Some([0.0, 0.0, 400.0, 300.0]),
                opacity: 0.75,
                flags: group_flags::SCROLL | group_flags::ISOLATE | group_flags::ALPHA_MASK,
            },
            Some(64usize),
        ),
        (
            SceneOp::NodePlace {
                node_id: 10,
                parent: None,
                order: 1,
            },
            Some(15usize),
        ),
        (
            SceneOp::NodePlace {
                node_id: 11,
                parent: Some(21),
                order: 2,
            },
            Some(15usize),
        ),
        // Empty path + solid paint
        (
            SceneOp::NodeSetFill {
                node_id: 30,
                rule: fill_rule::NONZERO,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                opacity: 1.0,
                clip: None,
                paint: FillPaint::Solid {
                    rgba: [10, 20, 30, 255],
                },
                verbs: vec![],
                points: vec![],
            },
            Some(65usize),
        ),
        // All 5 verbs + linear gradient + clip
        (
            SceneOp::NodeSetFill {
                node_id: 31,
                rule: fill_rule::EVEN_ODD,
                transform: [1.0, 0.5, -0.5, 1.0, 10.0, 20.0],
                opacity: 0.5,
                clip: Some([0.0, 0.0, 100.0, 100.0]),
                paint: FillPaint::Linear {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 50.0,
                    y1: 50.0,
                    stops: vec![
                        GradientStop {
                            offset: 0.0,
                            rgba: [255, 0, 0, 255],
                        },
                        GradientStop {
                            offset: 0.5,
                            rgba: [0, 255, 0, 200],
                        },
                        GradientStop {
                            offset: 1.0,
                            rgba: [0, 0, 255, 255],
                        },
                    ],
                },
                verbs: vec![
                    fill_verb::MOVE,
                    fill_verb::LINE,
                    fill_verb::QUAD,
                    fill_verb::CUBIC,
                    fill_verb::CLOSE,
                ],
                points: vec![
                    [0.0, 0.0],
                    [10.0, 0.0],
                    [15.0, 5.0],
                    [20.0, 10.0],
                    [25.0, 15.0],
                    [30.0, 20.0],
                    [0.0, 10.0],
                ],
            },
            None,
        ),
        // Radial gradient with radius = 0 (allowed)
        (
            SceneOp::NodeSetFill {
                node_id: 32,
                rule: fill_rule::NONZERO,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                opacity: 1.0,
                clip: None,
                paint: FillPaint::Radial {
                    cx: 10.0,
                    cy: 10.0,
                    radius: 0.0,
                    stops: vec![GradientStop {
                        offset: 0.0,
                        rgba: [255, 255, 255, 255],
                    }],
                },
                verbs: vec![fill_verb::MOVE, fill_verb::CLOSE],
                points: vec![[1.0, 2.0]],
            },
            None,
        ),
        // Radial gradient with radius > 0
        (
            SceneOp::NodeSetFill {
                node_id: 33,
                rule: fill_rule::NONZERO,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                opacity: 0.9,
                clip: None,
                paint: FillPaint::Radial {
                    cx: 12.0,
                    cy: 14.0,
                    radius: 25.0,
                    stops: vec![
                        GradientStop {
                            offset: 0.25,
                            rgba: [1, 2, 3, 255],
                        },
                        GradientStop {
                            offset: 0.25,
                            rgba: [4, 5, 6, 255],
                        },
                    ],
                },
                verbs: vec![fill_verb::MOVE],
                points: vec![[3.0, 4.0]],
            },
            None,
        ),
        (
            SceneOp::NodeSetFillTransform {
                node_id: 31,
                transform: [0.0, -1.0, 1.0, 0.0, 50.0, 60.0],
                opacity: 0.8,
                clip: Some([1.0, 2.0, 99.0, 88.0]),
            },
            Some(51usize),
        ),
        (
            SceneOp::NodeSetFillTransform {
                node_id: 32,
                transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                opacity: 1.0,
                clip: None,
            },
            Some(51usize),
        ),
        (
            SceneOp::NodeSetTextureXf {
                node_id: 40,
                slot_id: 7,
                transform: [0.0, 1.0, -1.0, 0.0, 100.0, 50.0],
                w: 64.0,
                h: 32.0,
                uv_rect: [0.25, 0.125, 0.75, 0.875],
                opacity: 0.95,
                clip: Some([0.0, 0.0, 200.0, 200.0]),
            },
            Some(79usize),
        ),
        (
            SceneOp::NodeSetTextRun {
                node_id: 50,
                font_id: 1,
                size_px: 13.0,
                weight: 0,
                x: 8.0,
                y: 10.0,
                rgba: [0x11, 0x12, 0x13, 0xFF],
                text: String::new(),
            },
            Some(32usize),
        ),
        (
            SceneOp::NodeSetTextRun {
                node_id: 51,
                font_id: 2,
                size_px: 14.5,
                weight: 600,
                x: 16.0,
                y: 22.0,
                rgba: [0xF0, 0xF1, 0xF2, 0xFF],
                text: "Atrium — café 日本語".to_owned(),
            },
            None,
        ),
    ];

    for (op_val, expected_len) in ops {
        let bytes = op_val.encode().unwrap();
        if let Some(len) = expected_len {
            assert_eq!(bytes.len(), len, "unexpected encoded len for {op_val:?}");
        }
        let decoded = SceneOp::decode(&bytes).unwrap();
        assert_eq!(decoded, op_val);

        // Also round-trip via GuestMessage::Op(to_op_record).
        let msg = GuestMessage::Op(op_val.to_op_record().unwrap());
        let mut wire = Vec::new();
        msg.write_to(&mut wire).unwrap();
        let got = GuestMessage::read_from(&mut IoCursor::new(&wire))
            .unwrap()
            .unwrap();
        match got {
            GuestMessage::Op(rec) => assert_eq!(rec.decode_scene_op().unwrap(), op_val),
            other => panic!("expected GuestMessage::Op, got {other:?}"),
        }
    }
}

#[test]
fn guest_v2_messages_full_roundtrip() {
    let msgs = vec![
        GuestMessage::FontOpen(FontOpen {
            req_id: 1,
            name: "Inter".to_owned(),
        }),
        GuestMessage::FontClose { font_id: 7 },
        GuestMessage::TextMeasure(TextMeasure {
            req_id: 2,
            font_id: 7,
            size_px: 13.5,
            weight: 500,
            text: "Hello, Atrium!".to_owned(),
        }),
        GuestMessage::PopupOpen(PopupOpen {
            popup_id: 100,
            parent_window: 1,
            anchor: [10.0, 20.0, 0.0, 0.0],
            side: popup_side::BELOW,
            align: popup_align::START,
            width: 240,
            height: 180,
            grab: true,
        }),
        GuestMessage::PopupOpen(PopupOpen {
            popup_id: 101,
            parent_window: 1,
            anchor: [10.0, 20.0, 80.0, 28.0],
            side: popup_side::RIGHT,
            align: popup_align::END,
            width: 160,
            height: 90,
            grab: false,
        }),
        GuestMessage::PopupPlace(PopupPlace {
            popup_id: 100,
            anchor: [30.0, 40.0, 50.0, 24.0],
            side: popup_side::ABOVE,
            align: popup_align::CENTER,
            width: 300,
            height: 200,
        }),
        GuestMessage::PopupClose { popup_id: 100 },
        // ClearAppMenu (0 sections)
        GuestMessage::AppMenu(AppMenuMessage {
            window: 1,
            app_name: String::new(),
            sections: vec![],
        }),
        // Populated multi-section menu
        GuestMessage::AppMenu(AppMenuMessage {
            window: 1,
            app_name: "7-Zip File Manager".to_owned(),
            sections: vec![
                AppMenuSection {
                    title: "File".to_owned(),
                    items: vec![
                        AppMenuItem::Action {
                            label: "Open...".to_owned(),
                            enabled: true,
                        },
                        AppMenuItem::Separator,
                        AppMenuItem::Action {
                            label: "Exit".to_owned(),
                            enabled: false,
                        },
                    ],
                },
                AppMenuSection {
                    title: "View".to_owned(),
                    items: vec![
                        AppMenuItem::Check {
                            label: "Toolbar".to_owned(),
                            enabled: true,
                            checked: true,
                        },
                        AppMenuItem::Radio {
                            label: "Details".to_owned(),
                            enabled: true,
                            checked: false,
                        },
                    ],
                },
            ],
        }),
    ];

    // Check exact fixed wire payload lengths.
    assert_eq!(msgs[1].to_record().unwrap().body.len(), FONT_CLOSE_LEN);
    assert_eq!(msgs[3].to_record().unwrap().body.len(), POPUP_OPEN_LEN);
    assert_eq!(msgs[5].to_record().unwrap().body.len(), POPUP_PLACE_LEN);
    assert_eq!(msgs[6].to_record().unwrap().body.len(), POPUP_CLOSE_LEN);
    assert_eq!(msgs[7].to_record().unwrap().body.len(), 7);

    let mut stream = Vec::new();
    for m in &msgs {
        m.write_to(&mut stream).unwrap();
    }
    let mut cur = IoCursor::new(&stream);
    let mut got = Vec::new();
    while let Some(m) = GuestMessage::read_from(&mut cur).unwrap() {
        got.push(m);
    }
    assert_eq!(got, msgs);
}

#[test]
fn host_v2_messages_full_roundtrip() {
    let msgs = vec![
        HostMessage::Appearance(Appearance {
            scheme: appearance_scheme::LIGHT,
            high_contrast: false,
            accent: 0x004A_7CE2,
            text_size_milli: 0,
            host_features: FEATURE_SCENE_V2 | FEATURE_APPEARANCE | FEATURE_POPUPS,
        }),
        HostMessage::Appearance(Appearance {
            scheme: appearance_scheme::DARK,
            high_contrast: true,
            accent: 0x006C_9EF8,
            text_size_milli: 1250,
            host_features: FEATURE_SCENE_V2
                | FEATURE_APPEARANCE
                | FEATURE_APP_MENU
                | FEATURE_POPUPS,
        }),
        HostMessage::FontReply(FontReply {
            req_id: 1,
            font_id: 0,
            units_per_em: 0,
            ascent_units: 0,
            descent_units: 0,
            mono_advance_units: 0,
        }),
        HostMessage::FontReply(FontReply {
            req_id: 2,
            font_id: 42,
            units_per_em: 2048,
            ascent_units: 1900,
            descent_units: -500,
            mono_advance_units: 1229,
        }),
        HostMessage::TextMeasureReply(TextMeasureReply {
            req_id: 3,
            width_px: 123.75,
            ascent_px: 12.0,
            descent_px: -3.5,
        }),
        HostMessage::PopupEvent(PopupEvent::Placed {
            popup_id: 100,
            x: 12.0,
            y: 44.0,
            width: 240.0,
            height: 180.0,
            side: popup_side::BELOW,
        }),
        HostMessage::PopupEvent(PopupEvent::Dismissed {
            popup_id: 100,
            reason: popup_dismiss::PRESS_OUTSIDE,
        }),
        HostMessage::AppMenuPicked(AppMenuPicked {
            window: 1,
            menu: 0,
            index: 2,
        }),
    ];

    assert_eq!(msgs[0].to_record().unwrap().body.len(), APPEARANCE_LEN);
    assert_eq!(msgs[2].to_record().unwrap().body.len(), FONT_REPLY_LEN);
    assert_eq!(
        msgs[4].to_record().unwrap().body.len(),
        TEXT_MEASURE_REPLY_LEN
    );
    assert_eq!(msgs[5].to_record().unwrap().body.len(), POPUP_EVENT_LEN);
    assert_eq!(msgs[6].to_record().unwrap().body.len(), POPUP_EVENT_LEN);
    assert_eq!(msgs[7].to_record().unwrap().body.len(), APP_MENU_PICKED_LEN);

    let mut stream = Vec::new();
    for m in &msgs {
        m.write_to(&mut stream).unwrap();
    }
    let mut cur = IoCursor::new(&stream);
    let mut got = Vec::new();
    while let Some(m) = HostMessage::read_from(&mut cur).unwrap() {
        got.push(m);
    }
    assert_eq!(got, msgs);
}

#[test]
fn input_focus_legacy_6b_and_v2_7b_compat() {
    // Legacy 6B decodes to cause = 0.
    let legacy6 = [5u8, 7, 0, 0, 0, 1];
    assert_eq!(
        InputEvent::decode(&legacy6).unwrap(),
        InputEvent::Focus {
            window: 7,
            focused: true,
            cause: focus_cause::UNKNOWN,
        }
    );

    // Encoding cause = 0 produces exact 6B wire bytes.
    let enc0 = InputEvent::Focus {
        window: 7,
        focused: true,
        cause: focus_cause::UNKNOWN,
    }
    .encode()
    .unwrap();
    assert_eq!(enc0, legacy6);

    // 7B with explicit cause = 0 also decodes cleanly.
    let v2_zero = [5u8, 7, 0, 0, 0, 1, 0];
    assert_eq!(
        InputEvent::decode(&v2_zero).unwrap(),
        InputEvent::Focus {
            window: 7,
            focused: true,
            cause: focus_cause::UNKNOWN,
        }
    );

    // Causes 1..=4 encode to 7B and round-trip losslessly.
    for cause in [
        focus_cause::POINTER,
        focus_cause::KEYBOARD,
        focus_cause::PROGRAM,
        focus_cause::REMOTE,
    ] {
        let ev = InputEvent::Focus {
            window: 9,
            focused: false,
            cause,
        };
        let enc = ev.encode().unwrap();
        assert_eq!(enc.len(), 7);
        assert_eq!(enc[6], cause);
        assert_eq!(InputEvent::decode(&enc).unwrap(), ev);
    }

    // Invalid cause, invalid lengths, and invalid focused flag rejected.
    assert!(InputEvent::decode(&[5, 1, 0, 0, 0, 1, 5]).is_err());
    assert!(InputEvent::Focus {
        window: 1,
        focused: true,
        cause: 5,
    }
    .encode()
    .is_err());
    assert!(InputEvent::decode(&[5, 1, 0, 0, 0]).is_err());
    assert!(InputEvent::decode(&[5, 1, 0, 0, 0, 1, 2, 0]).is_err());
    assert!(InputEvent::decode(&[5, 1, 0, 0, 0, 2]).is_err());
}

#[test]
fn scene_op_v2_hostile_rect_group_place() {
    let mk_rect = |x: f32, y: f32, w: f32, h: f32, radius: f32| SceneOp::NodeSetRectRounded {
        node_id: 1,
        z: 0,
        x,
        y,
        w,
        h,
        radius,
        rgba: [1, 2, 3, 255],
    };
    let rect_bytes = mk_rect(0.0, 0.0, 10.0, 10.0, 2.0).encode().unwrap();
    assert!(SceneOp::decode(&rect_bytes[..33]).is_err());
    let mut rect_extra = rect_bytes.clone();
    rect_extra.push(0);
    assert!(SceneOp::decode(&rect_extra).is_err());

    for bad in [
        mk_rect(f32::NAN, 0.0, 10.0, 10.0, 2.0),
        mk_rect(0.0, f32::INFINITY, 10.0, 10.0, 2.0),
        mk_rect(32_769.0, 0.0, 10.0, 10.0, 2.0),
        mk_rect(0.0, 0.0, 0.0, 10.0, 2.0),
        mk_rect(0.0, 0.0, 10.0, -1.0, 2.0),
        mk_rect(0.0, 0.0, 32_769.0, 10.0, 2.0),
        mk_rect(0.0, 0.0, 10.0, 10.0, -0.1),
        mk_rect(0.0, 0.0, 10.0, 10.0, 32_769.0),
    ] {
        assert!(bad.encode().is_err(), "expected error for {bad:?}");
    }

    let mk_group = |transform: [f32; 6], clip: Option<[f32; 4]>, opacity: f32, flags: u32| {
        SceneOp::NodeSetGroup {
            node_id: 2,
            parent: Some(1),
            order: 0,
            transform,
            clip,
            opacity,
            flags,
        }
    };
    let id_t = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    let ok_clip = Some([0.0, 0.0, 10.0, 10.0]);
    let group_bytes = mk_group(id_t, ok_clip, 1.0, 0).encode().unwrap();
    assert!(SceneOp::decode(&group_bytes[..63]).is_err());
    let mut group_extra = group_bytes.clone();
    group_extra.push(0);
    assert!(SceneOp::decode(&group_extra).is_err());

    // Invalid has_parent = 2, has_clip = 2
    let mut bad_hp = group_bytes.clone();
    bad_hp[6] = 2;
    assert!(SceneOp::decode(&bad_hp).is_err());
    let mut bad_hc = group_bytes.clone();
    bad_hc[39] = 2;
    assert!(SceneOp::decode(&bad_hc).is_err());

    for bad in [
        mk_group([1.0, 0.0, 0.0, 2.0, 0.0, 0.0], ok_clip, 1.0, 0),
        mk_group([1.0, 0.1, 0.0, 1.0, 0.0, 0.0], ok_clip, 1.0, 0),
        mk_group([1.0, 0.0, 0.1, 1.0, 0.0, 0.0], ok_clip, 1.0, 0),
        mk_group([0.001, 0.0, 0.0, 0.001, 0.0, 0.0], ok_clip, 1.0, 0),
        mk_group([65.0, 0.0, 0.0, 65.0, 0.0, 0.0], ok_clip, 1.0, 0),
        mk_group([-1.0, 0.0, 0.0, -1.0, 0.0, 0.0], ok_clip, 1.0, 0),
        mk_group([1.0, 0.0, 0.0, 1.0, 40_000.0, 0.0], ok_clip, 1.0, 0),
        mk_group(id_t, ok_clip, -0.01, 0),
        mk_group(id_t, ok_clip, 1.01, 0),
        mk_group(id_t, ok_clip, f32::NAN, 0),
        mk_group(id_t, ok_clip, 1.0, 1 << 3),
        mk_group(id_t, Some([f32::NAN, 0.0, 10.0, 10.0]), 1.0, 0),
        mk_group(id_t, Some([0.0, 0.0, 32_769.0, 10.0]), 1.0, 0),
        mk_group(id_t, Some([20.0, 0.0, 10.0, 10.0]), 1.0, 0),
    ] {
        assert!(bad.encode().is_err(), "expected error for {bad:?}");
    }

    let place_bytes = SceneOp::NodePlace {
        node_id: 1,
        parent: Some(2),
        order: 3,
    }
    .encode()
    .unwrap();
    assert!(SceneOp::decode(&place_bytes[..14]).is_err());
    let mut place_extra = place_bytes.clone();
    place_extra.push(0);
    assert!(SceneOp::decode(&place_extra).is_err());
    let mut place_bad_hp = place_bytes;
    place_bad_hp[6] = 2;
    assert!(SceneOp::decode(&place_bad_hp).is_err());
}

#[test]
fn scene_op_v2_hostile_fill_and_transform() {
    let solid_white = FillPaint::Solid {
        rgba: [255, 255, 255, 255],
    };
    let ok_verbs = vec![fill_verb::MOVE, fill_verb::LINE, fill_verb::CLOSE];
    let ok_points = vec![[0.0, 0.0], [10.0, 10.0]];
    let mk_fill = |opacity: f32, paint: FillPaint, verbs: Vec<u8>, points: Vec<[f32; 2]>| {
        SceneOp::NodeSetFill {
            node_id: 1,
            rule: fill_rule::NONZERO,
            transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            opacity,
            clip: None,
            paint,
            verbs,
            points,
        }
    };
    let fill_bytes = mk_fill(1.0, solid_white.clone(), ok_verbs.clone(), ok_points.clone())
        .encode()
        .unwrap();

    // Trailing byte rejected.
    let mut fill_extra = fill_bytes.clone();
    fill_extra.push(0);
    assert!(SceneOp::decode(&fill_extra).is_err());

    // Invalid rule = 2, unknown paint_kind = 3.
    let mut bad_rule = fill_bytes.clone();
    bad_rule[6] = 2;
    assert!(SceneOp::decode(&bad_rule).is_err());
    let mut bad_paint = fill_bytes.clone();
    bad_paint[52] = 3;
    assert!(SceneOp::decode(&bad_paint).is_err());

    // Pre-allocation OOM bomb: verb_count = MAX_FILL_VERBS + 1 in header-only buffer!
    let mut verb_bomb = fill_bytes[..57].to_vec();
    verb_bomb.extend_from_slice(&((MAX_FILL_VERBS as u32) + 1).to_le_bytes());
    assert!(matches!(
        SceneOp::decode(&verb_bomb),
        Err(WireError::InvalidField(_))
    ));

    // Pre-allocation OOM bomb: point_count = MAX_FILL_POINTS + 1 in tiny buffer!
    let mut point_bomb = fill_bytes[..57].to_vec();
    point_bomb.extend_from_slice(&0u32.to_le_bytes()); // 0 verbs
    point_bomb.extend_from_slice(&((MAX_FILL_POINTS as u32) + 1).to_le_bytes());
    assert!(matches!(
        SceneOp::decode(&point_bomb),
        Err(WireError::InvalidField(_))
    ));

    // Gradient stop count = 0 and 17 rejected on decode before allocation.
    for bad_stops in [0u8, (MAX_FILL_STOPS as u8) + 1] {
        let mut buf = fill_bytes[..52].to_vec();
        buf.push(1); // Linear
        for v in [0.0f32, 0.0, 10.0, 10.0] {
            buf.extend_from_slice(&v.to_le_bytes());
        }
        buf.push(bad_stops);
        assert!(SceneOp::decode(&buf).is_err());
    }

    // Invalid fills via validate/encode.
    for bad in [
        // Decreasing stop offsets
        mk_fill(
            1.0,
            FillPaint::Linear {
                x0: 0.0,
                y0: 0.0,
                x1: 10.0,
                y1: 10.0,
                stops: vec![
                    GradientStop {
                        offset: 0.5,
                        rgba: [0; 4],
                    },
                    GradientStop {
                        offset: 0.2,
                        rgba: [0; 4],
                    },
                ],
            },
            ok_verbs.clone(),
            ok_points.clone(),
        ),
        // Stop offset < 0 / > 1 / NaN
        mk_fill(
            1.0,
            FillPaint::Linear {
                x0: 0.0,
                y0: 0.0,
                x1: 10.0,
                y1: 10.0,
                stops: vec![GradientStop {
                    offset: -0.1,
                    rgba: [0; 4],
                }],
            },
            ok_verbs.clone(),
            ok_points.clone(),
        ),
        mk_fill(
            1.0,
            FillPaint::Linear {
                x0: 0.0,
                y0: 0.0,
                x1: 10.0,
                y1: 10.0,
                stops: vec![GradientStop {
                    offset: 1.1,
                    rgba: [0; 4],
                }],
            },
            ok_verbs.clone(),
            ok_points.clone(),
        ),
        mk_fill(
            1.0,
            FillPaint::Linear {
                x0: 0.0,
                y0: 0.0,
                x1: 10.0,
                y1: 10.0,
                stops: vec![GradientStop {
                    offset: f32::NAN,
                    rgba: [0; 4],
                }],
            },
            ok_verbs.clone(),
            ok_points.clone(),
        ),
        // Radial radius < 0
        mk_fill(
            1.0,
            FillPaint::Radial {
                cx: 0.0,
                cy: 0.0,
                radius: -1.0,
                stops: vec![GradientStop {
                    offset: 0.0,
                    rgba: [0; 4],
                }],
            },
            ok_verbs.clone(),
            ok_points.clone(),
        ),
        // First verb != MOVE
        mk_fill(1.0, solid_white.clone(), vec![fill_verb::LINE], vec![[1.0, 2.0]]),
        // Unknown verb 5
        mk_fill(
            1.0,
            solid_white.clone(),
            vec![fill_verb::MOVE, 5],
            vec![[1.0, 2.0]],
        ),
        // Mismatched point_count
        mk_fill(
            1.0,
            solid_white.clone(),
            vec![fill_verb::MOVE, fill_verb::QUAD],
            vec![[0.0, 0.0], [1.0, 1.0]],
        ),
        // NaN / out-of-range point
        mk_fill(
            1.0,
            solid_white.clone(),
            ok_verbs.clone(),
            vec![[f32::NAN, 0.0], [1.0, 1.0]],
        ),
        mk_fill(
            1.0,
            solid_white.clone(),
            ok_verbs.clone(),
            vec![[40_000.0, 0.0], [1.0, 1.0]],
        ),
        // Opacity > 1
        mk_fill(1.5, solid_white, ok_verbs, ok_points),
    ] {
        assert!(bad.encode().is_err(), "expected error for {bad:?}");
    }

    // NODE_SET_FILL_TRANSFORM hostile checks.
    let mk_ft = |transform: [f32; 6], opacity: f32| SceneOp::NodeSetFillTransform {
        node_id: 1,
        transform,
        opacity,
        clip: None,
    };
    let ft_bytes = mk_ft([1.0, 0.0, 0.0, 1.0, 0.0, 0.0], 0.5)
        .encode()
        .unwrap();
    assert!(SceneOp::decode(&ft_bytes[..50]).is_err());
    let mut ft_extra = ft_bytes.clone();
    ft_extra.push(0);
    assert!(SceneOp::decode(&ft_extra).is_err());
    let mut ft_bad_hc = ft_bytes;
    ft_bad_hc[34] = 2;
    assert!(SceneOp::decode(&ft_bad_hc).is_err());

    for bad in [
        mk_ft([f32::NAN, 0.0, 0.0, 1.0, 0.0, 0.0], 0.5),
        mk_ft([65.0, 0.0, 0.0, 1.0, 0.0, 0.0], 0.5),
        mk_ft([1.0, 0.0, 0.0, 1.0, 0.0, 0.0], -0.1),
    ] {
        assert!(bad.encode().is_err(), "expected error for {bad:?}");
    }
}

#[test]
fn scene_op_v2_hostile_texture_xf_and_text_run() {
    let mk_tx = |transform: [f32; 6], w: f32, h: f32, uv_rect: [f32; 4], opacity: f32| {
        SceneOp::NodeSetTextureXf {
            node_id: 1,
            slot_id: 2,
            transform,
            w,
            h,
            uv_rect,
            opacity,
            clip: None,
        }
    };
    let id_t = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    let full_uv = [0.0, 0.0, 1.0, 1.0];
    let tx_bytes = mk_tx(id_t, 64.0, 64.0, full_uv, 1.0).encode().unwrap();
    assert!(SceneOp::decode(&tx_bytes[..78]).is_err());
    let mut tx_extra = tx_bytes.clone();
    tx_extra.push(0);
    assert!(SceneOp::decode(&tx_extra).is_err());
    let mut tx_bad_hc = tx_bytes;
    tx_bad_hc[62] = 2;
    assert!(SceneOp::decode(&tx_bad_hc).is_err());

    for bad in [
        // Singular matrix (det = 0)
        mk_tx([1.0, 2.0, 2.0, 4.0, 0.0, 0.0], 64.0, 64.0, full_uv, 1.0),
        // Near-singular (det = 1e-6 < 1/4096)
        mk_tx([0.001, 0.0, 0.0, 0.001, 0.0, 0.0], 64.0, 64.0, full_uv, 1.0),
        // Linear > 64.0
        mk_tx([65.0, 0.0, 0.0, 1.0, 0.0, 0.0], 64.0, 64.0, full_uv, 1.0),
        mk_tx(id_t, 0.0, 64.0, full_uv, 1.0),
        mk_tx(id_t, 64.0, 32_769.0, full_uv, 1.0),
        mk_tx(id_t, 64.0, 64.0, [-0.1, 0.0, 1.0, 1.0], 1.0),
        mk_tx(id_t, 64.0, 64.0, [0.0, 0.0, 1.1, 1.0], 1.0),
        mk_tx(id_t, 64.0, 64.0, [0.8, 0.0, 0.2, 1.0], 1.0),
        mk_tx(id_t, 64.0, 64.0, [0.0, 0.9, 1.0, 0.1], 1.0),
        mk_tx(id_t, 64.0, 64.0, full_uv, 1.1),
    ] {
        assert!(bad.encode().is_err(), "expected error for {bad:?}");
    }

    let mk_tr = |font_id: u32, size_px: f32, weight: u16, x: f32, text: &str| {
        SceneOp::NodeSetTextRun {
            node_id: 1,
            font_id,
            size_px,
            weight,
            x,
            y: 0.0,
            rgba: [0, 0, 0, 255],
            text: text.to_owned(),
        }
    };
    let tr_bytes = mk_tr(1, 14.0, 400, 0.0, "hello").encode().unwrap();
    let mut tr_extra = tr_bytes.clone();
    tr_extra.push(b'!');
    assert!(SceneOp::decode(&tr_extra).is_err());

    // Pre-allocation OOM bomb: text_len = MAX_TEXT_RUN_BYTES + 1 with 0 payload bytes.
    let mut tr_bomb = tr_bytes[..28].to_vec();
    tr_bomb.extend_from_slice(&((MAX_TEXT_RUN_BYTES as u32) + 1).to_le_bytes());
    assert!(matches!(
        SceneOp::decode(&tr_bomb),
        Err(WireError::InvalidField(_))
    ));

    // Invalid UTF-8.
    let mut tr_utf8 = tr_bytes[..28].to_vec();
    tr_utf8.extend_from_slice(&2u32.to_le_bytes());
    tr_utf8.extend_from_slice(&[0xFF, 0xFE]);
    assert!(matches!(SceneOp::decode(&tr_utf8), Err(WireError::InvalidUtf8)));

    for bad in [
        mk_tr(0, 14.0, 400, 0.0, "hello"),
        mk_tr(1, 0.5, 400, 0.0, "hello"),
        mk_tr(1, 513.0, 400, 0.0, "hello"),
        mk_tr(1, f32::NAN, 400, 0.0, "hello"),
        mk_tr(1, 14.0, 50, 0.0, "hello"),
        mk_tr(1, 14.0, 99, 0.0, "hello"),
        mk_tr(1, 14.0, 901, 0.0, "hello"),
        mk_tr(1, 14.0, 400, 40_000.0, "hello"),
        mk_tr(1, 14.0, 400, 0.0, "a\0b"),
    ] {
        assert!(bad.encode().is_err(), "expected error for {bad:?}");
    }
}

#[test]
fn guest_v2_hostile_font_text_popup_menu() {
    // FontOpen hostile
    assert!(FontOpen::decode(&[1, 0, 0, 0, 0, 0]).is_err()); // empty name
    let mut font_bomb = 1u32.to_le_bytes().to_vec();
    font_bomb.extend_from_slice(&((MAX_FONT_NAME_BYTES as u16) + 1).to_le_bytes());
    assert!(matches!(
        FontOpen::decode(&font_bomb),
        Err(WireError::InvalidField(_))
    ));
    assert!(FontOpen {
        req_id: 1,
        name: "Inter\0".to_owned()
    }
    .encode()
    .is_err());
    assert!(FontOpen {
        req_id: 1,
        name: "Inter\n".to_owned()
    }
    .encode()
    .is_err());
    assert!(FontOpen {
        req_id: 1,
        name: "Inter\x1b".to_owned()
    }
    .encode()
    .is_err());
    let mut font_utf8 = 1u32.to_le_bytes().to_vec();
    font_utf8.extend_from_slice(&2u16.to_le_bytes());
    font_utf8.extend_from_slice(&[0xFF, 0xFE]);
    assert!(matches!(FontOpen::decode(&font_utf8), Err(WireError::InvalidUtf8)));
    let mut font_extra = FontOpen {
        req_id: 1,
        name: "Inter".to_owned(),
    }
    .encode()
    .unwrap();
    font_extra.push(0);
    assert!(FontOpen::decode(&font_extra).is_err());

    // FontClose hostile
    assert!(font_close_decode(&[0, 0, 0, 0]).is_err());
    assert!(font_close_decode(&[1, 0, 0]).is_err());
    assert!(font_close_decode(&[1, 0, 0, 0, 0]).is_err());

    // TextMeasure hostile
    let valid_tm = TextMeasure {
        req_id: 1,
        font_id: 1,
        size_px: 14.0,
        weight: 400,
        text: "abc".to_owned(),
    };
    let tm_bytes = valid_tm.encode().unwrap();
    let mut tm_extra = tm_bytes.clone();
    tm_extra.push(0);
    assert!(TextMeasure::decode(&tm_extra).is_err());
    let mut tm_bomb = tm_bytes[..14].to_vec();
    tm_bomb.extend_from_slice(&((MAX_TEXT_RUN_BYTES as u32) + 1).to_le_bytes());
    assert!(matches!(
        TextMeasure::decode(&tm_bomb),
        Err(WireError::InvalidField(_))
    ));
    let mut tm_utf8 = tm_bytes[..14].to_vec();
    tm_utf8.extend_from_slice(&2u32.to_le_bytes());
    tm_utf8.extend_from_slice(&[0xFF, 0xFE]);
    assert!(matches!(TextMeasure::decode(&tm_utf8), Err(WireError::InvalidUtf8)));
    for bad in [
        TextMeasure {
            font_id: 0,
            ..valid_tm.clone()
        },
        TextMeasure {
            size_px: 0.5,
            ..valid_tm.clone()
        },
        TextMeasure {
            size_px: 600.0,
            ..valid_tm.clone()
        },
        TextMeasure {
            weight: 50,
            ..valid_tm.clone()
        },
        TextMeasure {
            text: "a\0b".to_owned(),
            ..valid_tm.clone()
        },
    ] {
        assert!(bad.encode().is_err());
    }

    // PopupOpen / PopupPlace / PopupClose hostile
    let valid_po = PopupOpen {
        popup_id: 1,
        parent_window: 1,
        anchor: [0.0, 0.0, 10.0, 10.0],
        side: 0,
        align: 0,
        width: 100,
        height: 100,
        grab: true,
    };
    let po_bytes = valid_po.encode().unwrap();
    assert!(PopupOpen::decode(&po_bytes[..34]).is_err());
    let mut po_extra = po_bytes.to_vec();
    po_extra.push(0);
    assert!(PopupOpen::decode(&po_extra).is_err());
    let mut po_bad_grab = po_bytes;
    po_bad_grab[34] = 2;
    assert!(PopupOpen::decode(&po_bad_grab).is_err());
    for bad in [
        PopupOpen {
            side: 4,
            ..valid_po
        },
        PopupOpen {
            align: 3,
            ..valid_po
        },
        PopupOpen {
            width: 0,
            ..valid_po
        },
        PopupOpen {
            height: MAX_SURFACE_DIM + 1,
            ..valid_po
        },
        PopupOpen {
            anchor: [f32::NAN, 0.0, 0.0, 0.0],
            ..valid_po
        },
        PopupOpen {
            anchor: [0.0, 0.0, -1.0, 0.0],
            ..valid_po
        },
        PopupOpen {
            anchor: [40_000.0, 0.0, 0.0, 0.0],
            ..valid_po
        },
    ] {
        assert!(bad.encode().is_err());
    }

    let valid_pp = PopupPlace {
        popup_id: 1,
        anchor: [0.0, 0.0, 0.0, 0.0],
        side: 1,
        align: 2,
        width: 50,
        height: 50,
    };
    let pp_bytes = valid_pp.encode().unwrap();
    assert!(PopupPlace::decode(&pp_bytes[..29]).is_err());
    let mut pp_extra = pp_bytes.to_vec();
    pp_extra.push(0);
    assert!(PopupPlace::decode(&pp_extra).is_err());
    assert!(PopupPlace {
        side: 4,
        ..valid_pp
    }
    .encode()
    .is_err());

    assert!(popup_close_decode(&[1, 0, 0]).is_err());
    assert!(popup_close_decode(&[1, 0, 0, 0, 0]).is_err());

    // AppMenu hostile
    let mut am_name_bomb = 1u32.to_le_bytes().to_vec();
    am_name_bomb.extend_from_slice(&((MAX_APP_MENU_NAME_BYTES as u16) + 1).to_le_bytes());
    assert!(matches!(
        AppMenuMessage::decode(&am_name_bomb),
        Err(WireError::InvalidField(_))
    ));

    // section_count = 9 header-only
    let mut am_sec_bomb = 1u32.to_le_bytes().to_vec();
    am_sec_bomb.extend_from_slice(&0u16.to_le_bytes());
    am_sec_bomb.push((MAX_APP_MENU_SECTIONS as u8) + 1);
    assert!(matches!(
        AppMenuMessage::decode(&am_sec_bomb),
        Err(WireError::InvalidField(_))
    ));

    // title_len = 65
    let mut am_title_bomb = 1u32.to_le_bytes().to_vec();
    am_title_bomb.extend_from_slice(&0u16.to_le_bytes());
    am_title_bomb.push(1); // 1 section
    am_title_bomb.extend_from_slice(&((MAX_APP_MENU_TITLE_BYTES as u16) + 1).to_le_bytes());
    am_title_bomb.extend_from_slice(&[b'A'; 4]);
    assert!(AppMenuMessage::decode(&am_title_bomb).is_err());

    // item_count = 33 header-only
    let mut am_item_bomb = 1u32.to_le_bytes().to_vec();
    am_item_bomb.extend_from_slice(&0u16.to_le_bytes());
    am_item_bomb.push(1);
    am_item_bomb.extend_from_slice(&4u16.to_le_bytes());
    am_item_bomb.extend_from_slice(b"File");
    am_item_bomb.push((MAX_APP_MENU_ITEMS as u8) + 1);
    assert!(matches!(
        AppMenuMessage::decode(&am_item_bomb),
        Err(WireError::InvalidField(_))
    ));

    // label_len = 129
    let mut am_label_bomb = 1u32.to_le_bytes().to_vec();
    am_label_bomb.extend_from_slice(&0u16.to_le_bytes());
    am_label_bomb.push(1);
    am_label_bomb.extend_from_slice(&4u16.to_le_bytes());
    am_label_bomb.extend_from_slice(b"File");
    am_label_bomb.push(1);
    am_label_bomb.push(0); // Action
    am_label_bomb.push(app_menu_flags::ENABLED);
    am_label_bomb.extend_from_slice(&((MAX_APP_MENU_LABEL_BYTES as u16) + 1).to_le_bytes());
    assert!(matches!(
        AppMenuMessage::decode(&am_label_bomb),
        Err(WireError::InvalidField(_))
    ));

    // Helper to build a single-item AppMenu raw body
    let mk_item_raw = |kind: u8, flags: u8, label: &[u8]| {
        let mut v = 1u32.to_le_bytes().to_vec();
        v.extend_from_slice(&0u16.to_le_bytes());
        v.push(1);
        v.extend_from_slice(&4u16.to_le_bytes());
        v.extend_from_slice(b"File");
        v.push(1);
        v.push(kind);
        v.push(flags);
        v.extend_from_slice(&(label.len() as u16).to_le_bytes());
        v.extend_from_slice(label);
        v
    };

    // Unknown kind = 4
    assert!(AppMenuMessage::decode(&mk_item_raw(4, 0, b"X")).is_err());
    // Action with checked bit set
    assert!(AppMenuMessage::decode(&mk_item_raw(0, app_menu_flags::CHECKED, b"X")).is_err());
    // Separator with non-zero flags or non-empty label
    assert!(AppMenuMessage::decode(&mk_item_raw(3, app_menu_flags::ENABLED, b"")).is_err());
    assert!(AppMenuMessage::decode(&mk_item_raw(3, 0, b"-")).is_err());
    // Control char in label
    assert!(AppMenuMessage::decode(&mk_item_raw(0, 1, b"Open\nNow")).is_err());
    // Invalid UTF-8 in label
    assert!(matches!(
        AppMenuMessage::decode(&mk_item_raw(0, 1, &[0xFF, 0xFE])),
        Err(WireError::InvalidUtf8)
    ));
    // Trailing byte on valid menu
    let mut am_trailing = mk_item_raw(0, 1, b"Open");
    am_trailing.push(0);
    assert!(AppMenuMessage::decode(&am_trailing).is_err());
    // Control char in app_name / title
    assert!(AppMenuMessage {
        window: 1,
        app_name: "Bad\x07App".to_owned(),
        sections: vec![],
    }
    .encode()
    .is_err());
    assert!(AppMenuMessage {
        window: 1,
        app_name: "App".to_owned(),
        sections: vec![AppMenuSection {
            title: "File\t".to_owned(),
            items: vec![],
        }],
    }
    .encode()
    .is_err());
}

#[test]
fn host_v2_hostile_and_reserved_tags() {
    // Appearance hostile
    let valid_app = Appearance {
        scheme: appearance_scheme::LIGHT,
        high_contrast: false,
        accent: 0,
        text_size_milli: 1000,
        host_features: 0,
    };
    let app_bytes = valid_app.encode().unwrap();
    assert!(Appearance::decode(&app_bytes[..16]).is_err());
    let mut app_extra = app_bytes.to_vec();
    app_extra.push(0);
    assert!(Appearance::decode(&app_extra).is_err());
    let mut app_bad_hc = app_bytes;
    app_bad_hc[4] = 2;
    assert!(Appearance::decode(&app_bad_hc).is_err());
    assert!(Appearance {
        scheme: 2,
        ..valid_app
    }
    .encode()
    .is_err());
    assert!(Appearance {
        text_size_milli: 99_999,
        ..valid_app
    }
    .encode()
    .is_err());

    // FontReply hostile lengths
    let fr_bytes = FontReply {
        req_id: 1,
        font_id: 2,
        units_per_em: 1000,
        ascent_units: 800,
        descent_units: -200,
        mono_advance_units: 600,
    }
    .encode();
    assert!(FontReply::decode(&fr_bytes[..23]).is_err());
    let mut fr_extra = fr_bytes.to_vec();
    fr_extra.push(0);
    assert!(FontReply::decode(&fr_extra).is_err());

    // TextMeasureReply hostile
    let valid_tmr = TextMeasureReply {
        req_id: 1,
        width_px: 10.0,
        ascent_px: 8.0,
        descent_px: -2.0,
    };
    let tmr_bytes = valid_tmr.encode().unwrap();
    assert!(TextMeasureReply::decode(&tmr_bytes[..15]).is_err());
    let mut tmr_extra = tmr_bytes.to_vec();
    tmr_extra.push(0);
    assert!(TextMeasureReply::decode(&tmr_extra).is_err());
    for bad in [
        TextMeasureReply {
            width_px: f32::NAN,
            ..valid_tmr
        },
        TextMeasureReply {
            width_px: -1.0,
            ..valid_tmr
        },
        TextMeasureReply {
            ascent_px: f32::INFINITY,
            ..valid_tmr
        },
        TextMeasureReply {
            descent_px: f32::NAN,
            ..valid_tmr
        },
    ] {
        assert!(bad.encode().is_err());
    }

    // PopupEvent hostile
    let pe_bytes = PopupEvent::Placed {
        popup_id: 1,
        x: 0.0,
        y: 0.0,
        width: 10.0,
        height: 10.0,
        side: 0,
    }
    .encode()
    .unwrap();
    assert!(PopupEvent::decode(&pe_bytes[..21]).is_err());
    let mut pe_extra = pe_bytes.to_vec();
    pe_extra.push(0);
    assert!(PopupEvent::decode(&pe_extra).is_err());
    for bad_kind in [0u8, 3u8] {
        let mut b = pe_bytes;
        b[4] = bad_kind;
        assert!(PopupEvent::decode(&b).is_err());
    }
    for bad in [
        PopupEvent::Placed {
            popup_id: 1,
            x: 0.0,
            y: 0.0,
            width: 10.0,
            height: 10.0,
            side: 4,
        },
        PopupEvent::Placed {
            popup_id: 1,
            x: 0.0,
            y: 0.0,
            width: -1.0,
            height: 10.0,
            side: 0,
        },
        PopupEvent::Placed {
            popup_id: 1,
            x: f32::NAN,
            y: 0.0,
            width: 10.0,
            height: 10.0,
            side: 0,
        },
        PopupEvent::Dismissed {
            popup_id: 1,
            reason: 3,
        },
    ] {
        assert!(bad.encode().is_err());
    }

    // AppMenuPicked hostile lengths
    let amp_bytes = AppMenuPicked {
        window: 1,
        menu: 0,
        index: 1,
    }
    .encode();
    assert!(AppMenuPicked::decode(&amp_bytes[..11]).is_err());
    let mut amp_extra = amp_bytes.to_vec();
    amp_extra.push(0);
    assert!(AppMenuPicked::decode(&amp_extra).is_err());

    // Reserved Vaahana tags 13, 14, 15 remain UnknownTag on GuestMessage::decode_record.
    for reserved in [tag::GPU_SURFACE, tag::FULLSCREEN, tag::SHADER_PROGRESS] {
        let rec = Record::new(reserved, vec![0; 8]).unwrap();
        assert!(matches!(
            GuestMessage::decode_record(rec),
            Err(WireError::UnknownTag(t)) if t == reserved
        ));
    }
}
