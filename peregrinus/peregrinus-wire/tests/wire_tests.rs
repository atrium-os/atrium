use std::io::Cursor as IoCursor;

use peregrinus_wire::{
    clipboard_record_decode, clipboard_record_encode, cursor_hint, op, pointer_lock_decode,
    read_record, rumble_decode, tag, try_read_record, write_record, Ack, Cursor, FrameBegin,
    GuestMessage, GuestSgSeg, HostMessage, InputEvent, MeshTri, OpRecord, PadState, PixelFormat,
    Record, RecordDecoder, SceneOp, ShmSurfaceDesc, WindowHeader, WireError, FEATURE_MESH_VIEW,
    FEATURE_SHM_SURFACE, MAX_CLIPBOARD_BYTES, MAX_MESH_TRIANGLES, MAX_RECORD_BYTES,
    MAX_SG_SEGMENTS, MAX_SURFACE_DIM, WINDOW_HEADER_LEN, WINDOW_MAGIC,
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
