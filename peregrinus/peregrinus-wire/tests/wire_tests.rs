use std::io::Cursor as IoCursor;

use peregrinus_wire::{
    app_menu_flags, appearance_scheme, clipboard_record_decode, clipboard_record_encode,
    cursor_hint, fill_rule, fill_verb, focus_cause, font_close_decode, group_flags, op,
    pointer_lock_decode, popup_align, popup_close_decode, popup_dismiss, popup_side, read_record,
    rumble_decode, tag, try_read_record, write_record, Ack, AppMenuItem, AppMenuMessage,
    AppMenuPicked, AppMenuSection, Appearance, Cursor, FillPaint, FontOpen, FontReply, FrameBegin,
    GlyphInstance, GradientStop, GuestMessage, GuestSgSeg, HostMessage, InputEvent, MeshTri,
    OpRecord, PadState, PixelFormat, PopupEvent, PopupOpen, PopupPlace, Record, RecordDecoder,
    SceneOp, ShmSurfaceDesc, TextMeasure, TextMeasureReply, WindowHeader, WireError,
    APPEARANCE_LEN, APP_MENU_PICKED_LEN, FEATURE_APPEARANCE, FEATURE_APP_MENU,
    FEATURE_GLYPH_RUN, FEATURE_GPU_RESOURCE, FEATURE_MESH_VIEW, FEATURE_POPUPS, FEATURE_SCENE_V2,
    FEATURE_SHM_SURFACE, FEATURE_TEXTURE_PERSP, FONT_CLOSE_LEN, FONT_REPLY_LEN, GLYPH_COLOR_FLAG,
    GLYPH_INSTANCE_LEN, GLYPH_RUN_HEADER_LEN, MAX_APP_MENU_ITEMS, MAX_APP_MENU_LABEL_BYTES,
    MAX_APP_MENU_NAME_BYTES, MAX_APP_MENU_SECTIONS, MAX_APP_MENU_TITLE_BYTES, MAX_CLIPBOARD_BYTES,
    MAX_FILL_POINTS, MAX_FILL_STOPS, MAX_FILL_VERBS, MAX_FONT_NAME_BYTES, MAX_GLYPH_RUN_GLYPHS,
    MAX_MESH_TRIANGLES, MAX_RECORD_BYTES, MAX_SCENE_COORD, MAX_SG_SEGMENTS, MAX_SURFACE_DIM,
    MAX_TEXTURE_PERSP_HOMOG_XY, MAX_TEXTURE_PERSP_PROJ, MAX_TEXT_RUN_BYTES,
    NODE_SET_TEXTURE_PERSP_LEN, POPUP_CLOSE_LEN, POPUP_EVENT_LEN, POPUP_OPEN_LEN, POPUP_PLACE_LEN,
    TEXT_MEASURE_REPLY_LEN, WINDOW_HEADER_LEN, WINDOW_MAGIC,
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
    assert_eq!(FEATURE_TEXTURE_PERSP, 1 << 7);
    assert_eq!(FEATURE_GLYPH_RUN, 1 << 8);
    let all_features = FEATURE_MESH_VIEW
        | FEATURE_SHM_SURFACE
        | FEATURE_GPU_RESOURCE
        | FEATURE_SCENE_V2
        | FEATURE_APPEARANCE
        | FEATURE_APP_MENU
        | FEATURE_POPUPS
        | FEATURE_TEXTURE_PERSP
        | FEATURE_GLYPH_RUN;
    assert_eq!(all_features, 0x1FF);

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
    assert_eq!(PixelFormat::from_u8(5), Some(PixelFormat::R8));
    assert_eq!(PixelFormat::from_u8(6), None);
    assert_eq!(PixelFormat::R8.bytes_per_pixel(), 1);
    assert_eq!(PixelFormat::Xbgr8.bytes_per_pixel(), 4);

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

#[test]
fn pixel_format_r8_slot_ops_and_shm_rejection() {
    // 8192 x 8192 x 1 B = 64 MiB == MAX_SURFACE_BYTES is valid for R8.
    let big_r8 = SceneOp::SlotSetBlob {
        slot_id: 1,
        width: MAX_SURFACE_DIM,
        height: MAX_SURFACE_DIM,
        format: PixelFormat::R8,
        sha256: [0xAB; 32],
    };
    let enc = big_r8.encode().unwrap();
    assert_eq!(enc.len(), 47);
    assert_eq!(enc[14], PixelFormat::R8 as u8);
    assert_eq!(SceneOp::decode(&enc).unwrap(), big_r8);

    // 4096 x 4097 x 4 B > 64 MiB fails for RGBA8, while 4096 x 4097 x 1 B passes for R8.
    assert!(SceneOp::SlotSetBlob {
        slot_id: 2,
        width: 4096,
        height: 4097,
        format: PixelFormat::Rgba8,
        sha256: [0; 32],
    }
    .validate()
    .is_err());
    assert!(SceneOp::SlotSetBlob {
        slot_id: 2,
        width: 4096,
        height: 4097,
        format: PixelFormat::R8,
        sha256: [0; 32],
    }
    .validate()
    .is_ok());

    // SlotUpdateRegion with odd dimensions (3 x 5 = 15 bytes, non-4-multiple) round-trips for R8.
    let pixels_r8: Vec<u8> = (0u8..15).collect();
    let upd_r8 = SceneOp::SlotUpdateRegion {
        slot_id: 3,
        x: 7,
        y: 11,
        width: 3,
        height: 5,
        format: PixelFormat::R8,
        pixels: pixels_r8.clone(),
    };
    let upd_enc = upd_r8.encode().unwrap();
    assert_eq!(upd_enc.len(), 27 + 15);
    assert_eq!(SceneOp::decode(&upd_enc).unwrap(), upd_r8);

    // Wrong byte counts rejected on encode and decode: 4 B/px supplied for R8, 1 B/px for RGBA8.
    assert!(matches!(
        SceneOp::SlotUpdateRegion {
            slot_id: 3,
            x: 0,
            y: 0,
            width: 3,
            height: 5,
            format: PixelFormat::R8,
            pixels: vec![0u8; 60],
        }
        .encode(),
        Err(WireError::LengthMismatch {
            expected: 15,
            actual: 60
        })
    ));
    assert!(matches!(
        SceneOp::SlotUpdateRegion {
            slot_id: 3,
            x: 0,
            y: 0,
            width: 3,
            height: 5,
            format: PixelFormat::Rgba8,
            pixels: pixels_r8,
        }
        .encode(),
        Err(WireError::LengthMismatch {
            expected: 60,
            actual: 15
        })
    ));

    // Craft raw SLOT_UPDATE_REGION with R8 format and 4 B/px payload -> rejected on decode.
    let mut bad_raw = Vec::new();
    bad_raw.extend_from_slice(&op::SLOT_UPDATE_REGION.to_le_bytes());
    bad_raw.extend_from_slice(&3u32.to_le_bytes());
    bad_raw.extend_from_slice(&0u32.to_le_bytes());
    bad_raw.extend_from_slice(&0u32.to_le_bytes());
    bad_raw.extend_from_slice(&2u32.to_le_bytes());
    bad_raw.extend_from_slice(&2u32.to_le_bytes());
    bad_raw.push(PixelFormat::R8 as u8);
    bad_raw.extend_from_slice(&16u32.to_le_bytes());
    bad_raw.extend_from_slice(&[0u8; 16]);
    assert!(matches!(
        SceneOp::decode(&bad_raw),
        Err(WireError::LengthMismatch {
            expected: 4,
            actual: 16
        })
    ));

    // ShmSurfaceDesc rejects PixelFormat::R8 on validate(), encode(), and raw decode().
    let shm_r8 = ShmSurfaceDesc {
        slot_id: 1,
        width: 8,
        height: 4,
        stride: 32,
        format: PixelFormat::R8,
        dmg_x: 0,
        dmg_y: 0,
        dmg_w: 8,
        dmg_h: 4,
        segments: vec![GuestSgSeg {
            gpa: 0x1000,
            len: 128,
        }],
    };
    assert!(matches!(
        shm_r8.validate(),
        Err(WireError::InvalidField(_))
    ));
    assert!(matches!(shm_r8.encode(), Err(WireError::InvalidField(_))));

    // Raw decode with byte 16 = 5 (R8) rejected even with valid 4-byte-aligned stride & segments,
    // AND rejected BEFORE segment allocation when nseg is huge.
    let mut shm_raw = ShmSurfaceDesc {
        format: PixelFormat::Rgba8,
        ..shm_r8
    }
    .encode()
    .unwrap();
    shm_raw[16] = PixelFormat::R8 as u8;
    assert!(matches!(
        ShmSurfaceDesc::decode(&shm_raw),
        Err(WireError::InvalidField(_))
    ));
    let mut shm_bomb = shm_raw[..40].to_vec();
    shm_bomb[36..40].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        ShmSurfaceDesc::decode(&shm_bomb),
        Err(WireError::InvalidField(_))
    ));
}

#[test]
fn scene_op_glyph_run_roundtrip_and_hostile() {
    let empty = SceneOp::NodeSetGlyphRun {
        node_id: 100,
        x: 12.5,
        y: -4.25,
        atlas_slot_id: 7,
        atlas_width: 1024,
        atlas_height: 512,
        rgba: [0x11, 0x22, 0x33, 0xFF],
        glyphs: vec![],
    };
    let empty_bytes = empty.encode().unwrap();
    assert_eq!(empty_bytes.len(), GLYPH_RUN_HEADER_LEN);
    assert_eq!(SceneOp::decode(&empty_bytes).unwrap(), empty);

    let mixed = SceneOp::NodeSetGlyphRun {
        node_id: 101,
        x: 100.0,
        y: 200.5,
        atlas_slot_id: 9,
        atlas_width: 1024,
        atlas_height: 1024,
        rgba: [0xF0, 0xE0, 0xD0, 0xCC],
        glyphs: vec![
            // Monochrome glyph in full 1024x1024 atlas
            GlyphInstance {
                dx: 0.0,
                dy: 0.0,
                atlas_u: 10,
                atlas_v: 20,
                atlas_w: 12,
                atlas_h: 16,
                bearing_x: 1.5,
                bearing_y: -12.0,
            },
            // Color emoji glyph in half-dimension (512x512) paired RGBA8 atlas
            GlyphInstance {
                dx: 14.0,
                dy: 0.0,
                atlas_u: GLYPH_COLOR_FLAG | 480,
                atlas_v: 480,
                atlas_w: 32,
                atlas_h: 32,
                bearing_x: 0.0,
                bearing_y: -28.0,
            },
            // Zero-size space glyph
            GlyphInstance {
                dx: 48.0,
                dy: 0.0,
                atlas_u: 0,
                atlas_v: 0,
                atlas_w: 0,
                atlas_h: 0,
                bearing_x: 0.0,
                bearing_y: 0.0,
            },
        ],
    };
    let mixed_bytes = mixed.encode().unwrap();
    assert_eq!(
        mixed_bytes.len(),
        GLYPH_RUN_HEADER_LEN + 3 * GLYPH_INSTANCE_LEN
    );
    assert_eq!(u16::from_le_bytes([mixed_bytes[0], mixed_bytes[1]]), op::NODE_SET_GLYPH_RUN);
    assert_eq!(
        u32::from_le_bytes([mixed_bytes[30], mixed_bytes[31], mixed_bytes[32], mixed_bytes[33]]),
        3
    );
    assert_eq!(SceneOp::decode(&mixed_bytes).unwrap(), mixed);

    // Round-trip via GuestMessage::Op(to_op_record).
    let msg = GuestMessage::Op(mixed.to_op_record().unwrap());
    let mut wire = Vec::new();
    msg.write_to(&mut wire).unwrap();
    match GuestMessage::read_from(&mut IoCursor::new(&wire))
        .unwrap()
        .unwrap()
    {
        GuestMessage::Op(rec) => assert_eq!(rec.decode_scene_op().unwrap(), mixed),
        other => panic!("expected GuestMessage::Op, got {other:?}"),
    }

    // Hostile decode checks: truncated header, trailing byte, pre-alloc OOM bombs.
    assert!(matches!(
        SceneOp::decode(&empty_bytes[..GLYPH_RUN_HEADER_LEN - 1]),
        Err(WireError::Truncated { .. })
    ));
    let mut extra = mixed_bytes.clone();
    extra.push(0);
    assert!(matches!(
        SceneOp::decode(&extra),
        Err(WireError::LengthMismatch { .. })
    ));

    let mut bomb_over = empty_bytes.clone();
    bomb_over[30..34].copy_from_slice(&((MAX_GLYPH_RUN_GLYPHS as u32) + 1).to_le_bytes());
    assert!(matches!(
        SceneOp::decode(&bomb_over),
        Err(WireError::InvalidField(_))
    ));

    let mut bomb_max = empty_bytes.clone();
    bomb_max[30..34].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        SceneOp::decode(&bomb_max),
        Err(WireError::InvalidField(_))
    ));

    let mut bomb_missing = empty_bytes.clone();
    bomb_missing[30..34].copy_from_slice(&(MAX_GLYPH_RUN_GLYPHS as u32).to_le_bytes());
    assert!(matches!(
        SceneOp::decode(&bomb_missing),
        Err(WireError::LengthMismatch { .. })
    ));

    // Validation rejects: non-finite / out-of-range coords, atlas dims, mono/color sub-rect, overflow.
    let ok_glyph = GlyphInstance {
        dx: 0.0,
        dy: 0.0,
        atlas_u: 0,
        atlas_v: 0,
        atlas_w: 8,
        atlas_h: 8,
        bearing_x: 0.0,
        bearing_y: 0.0,
    };
    let mk = |x: f32, y: f32, aw: u32, ah: u32, glyphs: Vec<GlyphInstance>| {
        SceneOp::NodeSetGlyphRun {
            node_id: 1,
            x,
            y,
            atlas_slot_id: 1,
            atlas_width: aw,
            atlas_height: ah,
            rgba: [0, 0, 0, 255],
            glyphs,
        }
    };
    for bad in [
        mk(f32::NAN, 0.0, 256, 256, vec![ok_glyph]),
        mk(0.0, f32::INFINITY, 256, 256, vec![ok_glyph]),
        mk(MAX_SCENE_COORD + 1.0, 0.0, 256, 256, vec![ok_glyph]),
        mk(0.0, -(MAX_SCENE_COORD + 1.0), 256, 256, vec![ok_glyph]),
        mk(0.0, 0.0, 0, 256, vec![]),
        mk(0.0, 0.0, 256, 0, vec![]),
        mk(0.0, 0.0, MAX_SURFACE_DIM + 1, 256, vec![]),
        mk(0.0, 0.0, 256, MAX_SURFACE_DIM + 1, vec![]),
        mk(
            0.0,
            0.0,
            256,
            256,
            vec![GlyphInstance {
                dx: f32::NAN,
                ..ok_glyph
            }],
        ),
        mk(
            0.0,
            0.0,
            256,
            256,
            vec![GlyphInstance {
                dy: MAX_SCENE_COORD + 1.0,
                ..ok_glyph
            }],
        ),
        mk(
            0.0,
            0.0,
            256,
            256,
            vec![GlyphInstance {
                bearing_x: f32::NEG_INFINITY,
                ..ok_glyph
            }],
        ),
        mk(
            0.0,
            0.0,
            256,
            256,
            vec![GlyphInstance {
                bearing_y: MAX_SCENE_COORD + 1.0,
                ..ok_glyph
            }],
        ),
        // Mono exceeds atlas_width / atlas_height
        mk(
            0.0,
            0.0,
            256,
            256,
            vec![GlyphInstance {
                atlas_u: 250,
                atlas_w: 7,
                ..ok_glyph
            }],
        ),
        mk(
            0.0,
            0.0,
            256,
            256,
            vec![GlyphInstance {
                atlas_v: 250,
                atlas_h: 7,
                ..ok_glyph
            }],
        ),
        // Color glyph exceeds half-dims (256/2 = 128) even though <= 256!
        mk(
            0.0,
            0.0,
            256,
            256,
            vec![GlyphInstance {
                atlas_u: GLYPH_COLOR_FLAG | 121,
                atlas_w: 8,
                ..ok_glyph
            }],
        ),
        mk(
            0.0,
            0.0,
            256,
            256,
            vec![GlyphInstance {
                atlas_u: GLYPH_COLOR_FLAG,
                atlas_v: 121,
                atlas_h: 8,
                ..ok_glyph
            }],
        ),
        // Color glyph on 1x1 atlas -> eff_w = 0, w = 1 rejected
        mk(
            0.0,
            0.0,
            1,
            1,
            vec![GlyphInstance {
                atlas_u: GLYPH_COLOR_FLAG,
                atlas_w: 1,
                atlas_h: 0,
                ..ok_glyph
            }],
        ),
        // Exceeds MAX_GLYPH_RUN_GLYPHS
        mk(0.0, 0.0, 256, 256, vec![ok_glyph; MAX_GLYPH_RUN_GLYPHS + 1]),
    ] {
        assert!(bad.validate().is_err(), "expected error for {bad:?}");
    }

    // Integer overflow checks on u + w and v + h.
    assert!(matches!(
        mk(
            0.0,
            0.0,
            256,
            256,
            vec![GlyphInstance {
                atlas_u: GLYPH_COLOR_FLAG | 0x7FFF_FFFF,
                atlas_w: u32::MAX,
                ..ok_glyph
            }]
        )
        .validate(),
        Err(WireError::Overflow(_))
    ));
    assert!(matches!(
        mk(
            0.0,
            0.0,
            256,
            256,
            vec![GlyphInstance {
                atlas_v: u32::MAX,
                atlas_h: 1,
                ..ok_glyph
            }]
        )
        .validate(),
        Err(WireError::Overflow(_))
    ));
}

#[test]
fn scene_op_texture_persp_roundtrip_and_hostile() {
    // 1. Projective 3D tilted quad with clip: Some(...)
    let tilted = SceneOp::NodeSetTexturePersp {
        node_id: 200,
        slot_id: 4,
        homography: [
            160.0, 12.0, 24.0, // row 0
            -8.0, 120.0, 32.0, // row 1
            0.25, -0.1, 1.0, // row 2 (W >= 0.9 at all 4 corners)
        ],
        uv_rect: [0.125, 0.25, 0.875, 0.75],
        opacity: 0.85,
        clip: Some([10.0, 20.0, 300.0, 240.0]),
    };
    let tilted_bytes = tilted.encode().unwrap();
    assert_eq!(tilted_bytes.len(), NODE_SET_TEXTURE_PERSP_LEN);
    assert_eq!(
        u16::from_le_bytes([tilted_bytes[0], tilted_bytes[1]]),
        op::NODE_SET_TEXTURE_PERSP
    );
    assert_eq!(SceneOp::decode(&tilted_bytes).unwrap(), tilted);

    // 2. Full HD 1920x1080 quad with clip: None -> bytes 66..83 must all be 0.
    let hd = SceneOp::NodeSetTexturePersp {
        node_id: 201,
        slot_id: 5,
        homography: [1920.0, 0.0, 0.0, 0.0, 1080.0, 0.0, 0.0, 0.0, 1.0],
        uv_rect: [0.0, 0.0, 1.0, 1.0],
        opacity: 1.0,
        clip: None,
    };
    let hd_bytes = hd.encode().unwrap();
    assert_eq!(hd_bytes.len(), NODE_SET_TEXTURE_PERSP_LEN);
    assert!(hd_bytes[66..83].iter().all(|&b| b == 0));
    assert_eq!(SceneOp::decode(&hd_bytes).unwrap(), hd);

    // Round-trip via GuestMessage::Op(to_op_record).
    let msg = GuestMessage::Op(tilted.to_op_record().unwrap());
    let mut wire = Vec::new();
    msg.write_to(&mut wire).unwrap();
    match GuestMessage::read_from(&mut IoCursor::new(&wire))
        .unwrap()
        .unwrap()
    {
        GuestMessage::Op(rec) => assert_eq!(rec.decode_scene_op().unwrap(), tilted),
        other => panic!("expected GuestMessage::Op, got {other:?}"),
    }

    // 3. Negative-determinant horizontal flip + degenerate UV edge accepted.
    let flipped = SceneOp::NodeSetTexturePersp {
        node_id: 202,
        slot_id: 5,
        homography: [-100.0, 0.0, 100.0, 0.0, 50.0, 0.0, 0.0, 0.0, 1.0],
        uv_rect: [0.5, 0.0, 0.5, 1.0],
        opacity: 0.5,
        clip: Some([0.0, 0.0, 0.0, 50.0]),
    };
    assert_eq!(SceneOp::decode(&flipped.encode().unwrap()).unwrap(), flipped);

    // 4. Boundary W == 1e-3_f32 (f64::from(1e-3_f32) > 1e-3_f64) accepted; below rejected.
    let w_ok = SceneOp::NodeSetTexturePersp {
        node_id: 203,
        slot_id: 5,
        homography: [10.0, 0.0, 0.0, 0.0, 10.0, 0.0, 0.0, 0.0, 1e-3_f32],
        uv_rect: [0.0, 0.0, 1.0, 1.0],
        opacity: 1.0,
        clip: None,
    };
    assert!(w_ok.validate().is_ok());
    let w_below = SceneOp::NodeSetTexturePersp {
        node_id: 203,
        slot_id: 5,
        homography: [10.0, 0.0, 0.0, 0.0, 10.0, 0.0, 0.0, 0.0, 0.0009999999_f32],
        uv_rect: [0.0, 0.0, 1.0, 1.0],
        opacity: 1.0,
        clip: None,
    };
    assert!(w_below.validate().is_err());

    // 5. Boundary |h[6..9]| == 64.0 and |h[0..6]| == 2_097_152.0 (with h[8] = 64.0) accepted.
    let bound_ok = SceneOp::NodeSetTexturePersp {
        node_id: 204,
        slot_id: 5,
        homography: [
            MAX_TEXTURE_PERSP_HOMOG_XY,
            0.0,
            0.0,
            0.0,
            MAX_TEXTURE_PERSP_HOMOG_XY,
            0.0,
            0.0,
            0.0,
            MAX_TEXTURE_PERSP_PROJ,
        ],
        uv_rect: [0.0, 0.0, 1.0, 1.0],
        opacity: 1.0,
        clip: None,
    };
    assert!(bound_ok.validate().is_ok());

    // Hostile decode checks: truncated (82 B), trailing (84 B), has_clip = 2, non-zero ignored clip bytes when has_clip = 0.
    assert!(matches!(
        SceneOp::decode(&hd_bytes[..NODE_SET_TEXTURE_PERSP_LEN - 1]),
        Err(WireError::LengthMismatch { .. })
    ));
    let mut hd_extra = hd_bytes.clone();
    hd_extra.push(0);
    assert!(matches!(
        SceneOp::decode(&hd_extra),
        Err(WireError::LengthMismatch { .. })
    ));
    let mut bad_hc = hd_bytes.clone();
    bad_hc[66] = 2;
    assert!(matches!(
        SceneOp::decode(&bad_hc),
        Err(WireError::InvalidField(_))
    ));
    let mut nonzero_ignored_clip = hd_bytes.clone();
    nonzero_ignored_clip[67..71].copy_from_slice(&999.0f32.to_le_bytes());
    assert_eq!(SceneOp::decode(&nonzero_ignored_clip).unwrap(), hd);

    // Validation rejects (1-to-1 mirror of fresco_protocol::TexturePerspParams::validate()).
    let mk = |h: [f32; 9], uv: [f32; 4], opacity: f32, clip: Option<[f32; 4]>| {
        SceneOp::NodeSetTexturePersp {
            node_id: 1,
            slot_id: 1,
            homography: h,
            uv_rect: uv,
            opacity,
            clip,
        }
    };
    let ok_h = [100.0, 0.0, 0.0, 0.0, 100.0, 0.0, 0.0, 0.0, 1.0];
    let ok_uv = [0.0, 0.0, 1.0, 1.0];
    for bad in [
        // Non-finite
        mk([f32::NAN, 0.0, 0.0, 0.0, 100.0, 0.0, 0.0, 0.0, 1.0], ok_uv, 1.0, None),
        mk([100.0, 0.0, 0.0, 0.0, 100.0, 0.0, 0.0, 0.0, f32::INFINITY], ok_uv, 1.0, None),
        mk(ok_h, [f32::NAN, 0.0, 1.0, 1.0], 1.0, None),
        mk(ok_h, ok_uv, f32::NAN, None),
        mk(ok_h, ok_uv, 1.0, Some([0.0, f32::INFINITY, 10.0, 10.0])),
        // |h[6..9]| > 64.0
        mk([100.0, 0.0, 0.0, 0.0, 100.0, 0.0, 0.0, 0.0, MAX_TEXTURE_PERSP_PROJ + 0.5], ok_uv, 1.0, None),
        mk([100.0, 0.0, 0.0, 0.0, 100.0, 0.0, MAX_TEXTURE_PERSP_PROJ + 0.5, 0.0, 1.0], ok_uv, 1.0, None),
        // |h[0..6]| > MAX_TEXTURE_PERSP_HOMOG_XY
        mk([MAX_TEXTURE_PERSP_HOMOG_XY + 1.0, 0.0, 0.0, 0.0, 100.0, 0.0, 0.0, 0.0, 64.0], ok_uv, 1.0, None),
        // Singular / rank-2 / near-singular (det = 1/16384 < 1/4096)
        mk([1.0, 2.0, 0.0, 2.0, 4.0, 0.0, 0.0, 0.0, 1.0], ok_uv, 1.0, None),
        mk([1.0 / 128.0, 0.0, 0.0, 0.0, 1.0 / 128.0, 0.0, 0.0, 0.0, 1.0], ok_uv, 1.0, None),
        // Vanishing plane at corners
        mk([100.0, 0.0, 0.0, 0.0, 100.0, 0.0, 0.0, 0.0, 0.0], ok_uv, 1.0, None),
        mk([100.0, 0.0, 0.0, 0.0, 100.0, 0.0, 0.0, 0.0, -0.1], ok_uv, 1.0, None),
        mk([100.0, 0.0, 0.0, 0.0, 100.0, 0.0, 0.0, 0.0, 5e-4], ok_uv, 1.0, None),
        mk([100.0, 0.0, 0.0, 0.0, 100.0, 0.0, -0.6, -0.6, 1.0], ok_uv, 1.0, None),
        mk([100.0, 0.0, 0.0, 0.0, 100.0, 0.0, -1.0, 0.0, 1.0], ok_uv, 1.0, None),
        // Projected corner past +-32_768 even though |h[0..6]| <= MAX_HOMOG_XY
        mk([10.0, 0.0, 400.0, 0.0, 10.0, 0.0, 0.0, 0.0, 0.01], ok_uv, 1.0, None),
        // Invalid / inverted uv_rect
        mk(ok_h, [-0.1, 0.0, 1.0, 1.0], 1.0, None),
        mk(ok_h, [0.0, 0.0, 1.1, 1.0], 1.0, None),
        mk(ok_h, [0.6, 0.0, 0.4, 1.0], 1.0, None),
        mk(ok_h, [0.0, 0.7, 1.0, 0.2], 1.0, None),
        // Invalid opacity
        mk(ok_h, ok_uv, -0.01, None),
        mk(ok_h, ok_uv, 1.01, None),
        // Invalid / inverted clip
        mk(ok_h, ok_uv, 1.0, Some([-32_769.0, 0.0, 10.0, 10.0])),
        mk(ok_h, ok_uv, 1.0, Some([20.0, 0.0, 10.0, 10.0])),
        mk(ok_h, ok_uv, 1.0, Some([0.0, 20.0, 10.0, 10.0])),
    ] {
        assert!(bad.validate().is_err(), "expected error for {bad:?}");
    }

    // Next unused opcode 0x001D returns unsupported SceneOp opcode.
    assert!(matches!(
        SceneOp::decode(&0x001Du16.to_le_bytes()),
        Err(WireError::InvalidField("unsupported SceneOp opcode"))
    ));
}

#[test]
fn slot_update_region_record_bound_and_prealloc_checks() {
    let mk_header = |x: u32, y: u32, width: u32, height: u32, format: PixelFormat, plen: u32| {
        let mut hdr = Vec::with_capacity(27);
        hdr.extend_from_slice(&op::SLOT_UPDATE_REGION.to_le_bytes());
        hdr.extend_from_slice(&1u32.to_le_bytes()); // slot_id
        hdr.extend_from_slice(&x.to_le_bytes());
        hdr.extend_from_slice(&y.to_le_bytes());
        hdr.extend_from_slice(&width.to_le_bytes());
        hdr.extend_from_slice(&height.to_le_bytes());
        hdr.push(format as u8);
        hdr.extend_from_slice(&plen.to_le_bytes());
        assert_eq!(hdr.len(), 27);
        hdr
    };

    // 1. Accepted near-maximum boundary: 2537 x 6613 R8 = 16_777_181 B <= MAX_RECORD_BYTES - 28.
    let ok_len = 2537usize * 6613usize;
    assert_eq!(ok_len, 16_777_181);
    assert!(ok_len <= MAX_RECORD_BYTES - 28);
    let ok_op = SceneOp::SlotUpdateRegion {
        slot_id: 7,
        x: 3,
        y: 5,
        width: 2537,
        height: 6613,
        format: PixelFormat::R8,
        pixels: vec![0xA5u8; ok_len],
    };
    assert!(ok_op.validate().is_ok());
    let ok_raw = ok_op.encode().expect("2537x6613 R8 must encode");
    assert_eq!(ok_raw.len(), 27 + ok_len);
    let ok_rec = Record::new(tag::OP, ok_raw.clone()).expect("2537x6613 R8 must fit Record");
    assert_eq!(1 + ok_rec.body.len(), 28 + ok_len);
    assert_eq!(SceneOp::decode(&ok_raw).expect("2537x6613 R8 must decode"), ok_op);

    // 2. Exact first oversize boundary: 3289 x 5101 R8 = 16_777_189 B == MAX_RECORD_BYTES - 27.
    let over1_len = 3289usize * 5101usize;
    assert_eq!(over1_len, MAX_RECORD_BYTES - 27);
    let over1_op = SceneOp::SlotUpdateRegion {
        slot_id: 1,
        x: 0,
        y: 0,
        width: 3289,
        height: 5101,
        format: PixelFormat::R8,
        pixels: vec![0u8; over1_len],
    };
    assert!(matches!(
        over1_op.validate(),
        Err(WireError::RecordLength(16_777_217))
    ));
    assert!(matches!(
        over1_op.encode(),
        Err(WireError::RecordLength(16_777_217))
    ));
    let mut over1_raw = mk_header(0, 0, 3289, 5101, PixelFormat::R8, over1_len as u32);
    // Truncated 27-byte header must reject immediately before any allocation.
    assert!(matches!(
        SceneOp::decode(&over1_raw),
        Err(WireError::RecordLength(16_777_217))
    ));
    // Full 16_777_216-byte raw body must also reject with RecordLength(16_777_217).
    over1_raw.resize(27 + over1_len, 0);
    assert!(matches!(
        SceneOp::decode(&over1_raw),
        Err(WireError::RecordLength(16_777_217))
    ));
    assert!(matches!(
        Record::new(tag::OP, over1_raw),
        Err(WireError::RecordLength(16_777_217))
    ));

    // 3. 4096 x 4096 R8 = 16_777_216 B == MAX_RECORD_BYTES (raw body 16_777_243 B).
    let over2_len = 4096usize * 4096usize;
    assert_eq!(over2_len, MAX_RECORD_BYTES);
    let over2_op = SceneOp::SlotUpdateRegion {
        slot_id: 1,
        x: 0,
        y: 0,
        width: 4096,
        height: 4096,
        format: PixelFormat::R8,
        pixels: vec![0u8; over2_len],
    };
    assert!(matches!(
        over2_op.validate(),
        Err(WireError::RecordLength(16_777_244))
    ));
    assert!(matches!(
        over2_op.encode(),
        Err(WireError::RecordLength(16_777_244))
    ));
    let mut over2_raw = mk_header(0, 0, 4096, 4096, PixelFormat::R8, over2_len as u32);
    assert!(matches!(
        SceneOp::decode(&over2_raw),
        Err(WireError::RecordLength(16_777_244))
    ));
    over2_raw.resize(27 + over2_len, 0);
    assert!(matches!(
        SceneOp::decode(&over2_raw),
        Err(WireError::RecordLength(16_777_244))
    ));

    // 4. Truncated 27-byte header hostile pre-allocation bombs:
    //    - 8192 x 8192 R8 (64 MiB) -> RecordLength(67_108_892)
    //    - width = 8193, height = 1 (out of MAX_SURFACE_DIM) -> InvalidField
    //    - width = 0, height = 1 -> InvalidField
    //    - valid 1x1 dims with plen > MAX_RECORD_BYTES - 28 -> RecordLength
    let hdr_64m = mk_header(0, 0, 8192, 8192, PixelFormat::R8, 8192 * 8192);
    assert!(matches!(
        SceneOp::decode(&hdr_64m),
        Err(WireError::RecordLength(67_108_892))
    ));
    let hdr_bad_dim = mk_header(0, 0, MAX_SURFACE_DIM + 1, 1, PixelFormat::R8, MAX_SURFACE_DIM + 1);
    assert!(matches!(
        SceneOp::decode(&hdr_bad_dim),
        Err(WireError::InvalidField(_))
    ));
    let hdr_zero_dim = mk_header(0, 0, 0, 1, PixelFormat::R8, 0);
    assert!(matches!(
        SceneOp::decode(&hdr_zero_dim),
        Err(WireError::InvalidField(_))
    ));
    let hdr_huge_plen = mk_header(0, 0, 1, 1, PixelFormat::R8, (MAX_RECORD_BYTES - 27) as u32);
    assert!(matches!(
        SceneOp::decode(&hdr_huge_plen),
        Err(WireError::RecordLength(16_777_217))
    ));
    let hdr_max_plen = mk_header(0, 0, 1, 1, PixelFormat::R8, u32::MAX);
    assert!(matches!(
        SceneOp::decode(&hdr_max_plen),
        Err(WireError::RecordLength(_)) | Err(WireError::Overflow(_))
    ));

    // 5. Checked x + width and y + height overflow checks across validate(), encode(), and decode().
    let x_ovf = SceneOp::SlotUpdateRegion {
        slot_id: 1,
        x: u32::MAX,
        y: 0,
        width: 1,
        height: 1,
        format: PixelFormat::R8,
        pixels: vec![0u8; 1],
    };
    assert!(matches!(x_ovf.validate(), Err(WireError::Overflow(_))));
    assert!(matches!(x_ovf.encode(), Err(WireError::Overflow(_))));
    let mut x_ovf_raw = mk_header(u32::MAX, 0, 1, 1, PixelFormat::R8, 1);
    x_ovf_raw.push(0);
    assert!(matches!(SceneOp::decode(&x_ovf_raw), Err(WireError::Overflow(_))));

    let y_ovf = SceneOp::SlotUpdateRegion {
        slot_id: 1,
        x: 0,
        y: u32::MAX,
        width: 1,
        height: 1,
        format: PixelFormat::R8,
        pixels: vec![0u8; 1],
    };
    assert!(matches!(y_ovf.validate(), Err(WireError::Overflow(_))));
    assert!(matches!(y_ovf.encode(), Err(WireError::Overflow(_))));
    let mut y_ovf_raw = mk_header(0, u32::MAX, 1, 1, PixelFormat::R8, 1);
    y_ovf_raw.push(0);
    assert!(matches!(SceneOp::decode(&y_ovf_raw), Err(WireError::Overflow(_))));
}
