//! The split protocol: records round-trip, and nothing malformed decodes;
//! frame slots round-trip, and hostile slots are refused or yield a frame
//! that `Frame::validate` accepted (F3: the broker's only parsers).

use fresco_compute::fuzz::{frame, Rng};
use fresco_split::{slot, DragPhase, Input, Msg, Role, MSG_BYTES};

fn samples() -> Vec<Msg> {
    vec![
        Msg::WindowCreate { window: 3, width: 640, height: 480, role: Role::Dialog, pos: Some((-20, 30)), title: "Ünïcode tïtle".into(), embed_pending: false },
        Msg::WindowCreate { window: 4, width: 200, height: 40, role: Role::Document, pos: None, title: String::new(), embed_pending: true },
        Msg::WindowDestroy { window: 3 },
        Msg::WindowTitle { window: 9, title: "x".repeat(64) },
        Msg::FocusParent { window: 9 },
        Msg::WindowMinSize { window: 9, width: 320, height: 0 },
        Msg::WindowMinSize { window: 9, width: 8192, height: 8192 },
        Msg::FocusEmbed { window: 9, at: None },
        Msg::FocusEmbed { window: 9, at: Some([12.5, 40.0]) },
        Msg::Guard { window: 9, rect: Some([0, 80, 1000, 40]) },
        Msg::Guard { window: 9, rect: None },
        Msg::FrameReady { window: 1, slot: 1, seq: 77, commit: 1 << 33, animating: true },
        Msg::Client { width: 1920, height: 1080, refresh_mhz: 60000, pixels: false, scale_milli: 1000 },
        Msg::Client { width: 800, height: 600, refresh_mhz: 0, pixels: true, scale_milli: 1500 },
        Msg::Slots { window: 1, bytes: slot::DEFAULT_SLOT_BYTES },
        Msg::FrameDone { window: 1, slot: 0 },
        Msg::Geometry { window: 2, width: 1920, height: 1080 },
        Msg::Focus { window: 2, gained: true, cause: 2 },
        // A remote viewer moved the focus (fresco_protocol::focus_cause::REMOTE).
        Msg::Focus { window: 2, gained: true, cause: 4 },
        Msg::Visibility { window: 2, visible: false },
        Msg::Visibility { window: 2, visible: true },
        Msg::CloseRequested { window: 2 },
        Msg::RasterRefused { window: 2, cost_mops: 975_000, limit_mops: 2147 },
        Msg::Scale { window: 2, scale_milli: 1500, width: 1920, height: 57 },
        Msg::Input { window: 4, input: Input::Key { usage: 0x04, pressed: true, modifiers: 2, activation: [9; 16], repeat: true } },
        Msg::Input { window: 4, input: Input::Motion { x: 1.5, y: -2.0 } },
        Msg::Input { window: 4, input: Input::Button { x: 3.0, y: 4.0, button: 1, pressed: false, modifiers: 0, activation: [0; 16] } },
        Msg::Input { window: 4, input: Input::Scroll { dx: 0.0, dy: 3.0, phase: 3 } },
        Msg::Input { window: 4, input: Input::Magnify { x: 10.0, y: 20.5, scale: 1.25, phase: 2 } },
        Msg::DragFormat { window: 3, format: "text/plain;charset=utf-8".into() },
        Msg::DragBegin { window: 3, drag_id: 0x1234_5678_9abc_def0, activation: [5; 16] },
        Msg::DragOffer { window: 2, format: "image/png".into() },
        Msg::Drag { window: 2, phase: DragPhase::Over, drag_id: u64::MAX, x: 1.0, y: 2.5 },
        Msg::Drop { window: 2, x: 4.0, y: 5.0, activation: [6; 16] },
        Msg::DragEnd { window: 3, drag_id: 7, dropped: true },
        Msg::EmbedToken { window: 3, token: [7; 16] },
        Msg::PadConnect { window: 3, device: 9, vendor: 0x045e, product: 0x0b13, buttons: 15, axes: 7, name: "Wireless Controller".into() },
        Msg::Pad { window: 3, kind: fresco_split::PAD_DISCONNECT, device: 9, usage: 0, value: 0 },
        Msg::Pad { window: 3, kind: fresco_split::PAD_BUTTON, device: 9, usage: 0x0009_0001, value: 1 },
        Msg::Pad { window: 3, kind: fresco_split::PAD_AXIS, device: 9, usage: 0x0001_0030, value: -32768 },
        Msg::Pad { window: 3, kind: fresco_split::PAD_AXIS, device: 9, usage: 0x0001_0039, value: -1 },
        Msg::Pad { window: 3, kind: fresco_split::PAD_CLAIMED, device: 9, usage: 0, value: 1 },
        Msg::PadClaim { window: 3, device: 0, claim: true },
        Msg::PadClaim { window: 3, device: 9, claim: false },
        Msg::VideoRing { window: 3, layer: 2, width: 1920, height: 1080 },
        Msg::VideoFrame { window: 3, layer: 2, slot: 1, seq: 99, present_ns: 0x1234_5678_9abc },
        Msg::VideoPlace { window: 3, layer: 2, rect: Some([-10, 20, 640, 360]), protected: true },
        Msg::VideoPlace { window: 3, layer: 2, rect: None, protected: false },
        Msg::VideoDestroy { window: 3, layer: 2 },
        Msg::VideoRate { window: 3, layer: 2, hz_milli: 23_976 },
        Msg::VideoSlots { window: 3, layer: 2, bytes: 8294400 },
        Msg::VideoDone { window: 3, layer: 2, slot: 0 },
        Msg::VideoPresented { window: 3, layer: 2, seq: 99, vblank_ns: u64::MAX - 5, dropped: 2 },
        Msg::WindowCreate { window: 5, width: 200, height: 150, role: Role::Popup, pos: None, title: String::new(), embed_pending: false },
        Msg::PopupPlace { window: 5, parent: 3, anchor: [1.0, 2.0, 30.0, 20.0], side: 0, align: 1, width: 200, height: 150, grab: true },
        Msg::PopupPlace { window: 6, parent: 5, anchor: [0.0, 10.5, 200.0, 24.0], side: 2, align: 0, width: 160, height: 90, grab: false },
        Msg::PopupPlaced { window: 5, x: -12.5, y: 22.0, width: 200, height: 150, side: 1 },
        Msg::PopupDismissed { window: 5, reason: 0 },
        Msg::PopupGrant { window: 2, token: [7; 16], anchor: [900.0, 0.0, 30.0, 38.0], side: 0, align: 2, width: 320, height: 400 },
        Msg::PopupClaim { window: 4, token: [0xa5; 16], width: 300, height: 380 },
        Msg::PopupHosted { window: 2, token: [7; 16], open: true },
        Msg::PopupHosted { window: 2, token: [9; 16], open: false },
        Msg::Appearance { scheme: 1, high_contrast: true, accent: 3, text_size_milli: 0 },
        Msg::Appearance { scheme: 0, high_contrast: false, accent: 0, text_size_milli: 1500 },
        Msg::WindowFullScreen { window: 4, monitor: 0xfeed_beef_0000_0011 },
        Msg::Output { index: 0, count: 2, identity: 0x1234_5678_9abc_def0, rect: [0, 0, 1920, 1080], scale_milli: 1000, refresh_mhz: 60000, internal: true },
        Msg::Output { index: 1, count: 2, identity: 7, rect: [-1280, 0, 1280, 720], scale_milli: 1500, refresh_mhz: 59940, internal: false },
        Msg::StreamChanged { window: 3 },
        Msg::StreamData { window: 3, ticket: 9, slot: 1, len: 4 << 20 },
        Msg::StreamEnd { window: 3, ticket: 9, now: Some((0xdead_beef_0123_4567, 42)) },
        Msg::StreamEnd { window: 3, ticket: 10, now: None },
        Msg::StreamWant { window: 3, ticket: 11, base: Some((1, u64::MAX)), features: 1 },
        Msg::StreamWant { window: 3, ticket: 12, base: None, features: 0 },
        Msg::Remote { on: true, bytes: 4 << 20 },
        Msg::Remote { on: false, bytes: 0 },
        Msg::StreamDone { slot: 1 },
        Msg::OutputImport { window: 3, output_id: 7, generation: 0x1_0000_0002, width: 80, height: 60, bytes: 80 * 60 * 4, fence: 0xdead_beef_0000_0009 },
        Msg::OutputRetire { window: 3, output_id: 7, generation: 0x1_0000_0002 },
        Msg::OutputReleased { window: 3, output_id: 7, generation: 0x1_0000_0002 },
    ]
}

#[test]
fn output_import_and_retire_records_are_bounded() {
    let imp = Msg::OutputImport {
        window: 3,
        output_id: 7,
        generation: 1,
        width: 80,
        height: 60,
        bytes: 80 * 60 * 4,
        fence: 5,
    };
    assert!(imp.from_renderer());
    assert!(Msg::OutputRetire { window: 3, output_id: 7, generation: 1 }.from_renderer());
    assert!(!Msg::OutputReleased { window: 3, output_id: 7, generation: 1 }.from_renderer());

    // Zero output_id or generation refused.
    assert!(Msg::decode(&Msg::OutputImport { window: 3, output_id: 0, generation: 1, width: 80, height: 60, bytes: 80 * 60 * 4, fence: 5 }.encode()).is_err());
    assert!(Msg::decode(&Msg::OutputImport { window: 3, output_id: 7, generation: 0, width: 80, height: 60, bytes: 80 * 60 * 4, fence: 5 }.encode()).is_err());
    assert!(Msg::decode(&Msg::OutputRetire { window: 3, output_id: 0, generation: 1 }.encode()).is_err());
    assert!(Msg::decode(&Msg::OutputReleased { window: 3, output_id: 1, generation: 0 }.encode()).is_err());

    // Buffer too small for RGBA dimensions or above MAX_OUTPUT_BO_BYTES refused.
    assert!(Msg::decode(&Msg::OutputImport { window: 3, output_id: 7, generation: 1, width: 80, height: 60, bytes: 80 * 60 * 4 - 1, fence: 5 }.encode()).is_err());
    assert!(Msg::decode(&Msg::OutputImport {
        window: 3,
        output_id: 7,
        generation: 1,
        width: 80,
        height: 60,
        bytes: fresco_split::output_lease::MAX_OUTPUT_BO_BYTES + 1,
        fence: 5,
    }.encode()).is_err());

    // Non-zero trailing padding refused.
    let mut dirty_imp = imp.encode();
    dirty_imp[40] = 1;
    assert!(Msg::decode(&dirty_imp).is_err());
    let mut dirty_rel = Msg::OutputReleased { window: 3, output_id: 7, generation: 1 }.encode();
    dirty_rel[32] = 1;
    assert!(Msg::decode(&dirty_rel).is_err());
}

#[test]
fn stream_records_are_bounded() {
    // A version word without its flag, a third slot, a global record
    // naming a window: each refused.
    let mut b = Msg::StreamWant { window: 3, ticket: 1, base: None, features: 0 }.encode();
    b[16] = 1;
    assert!(Msg::decode(&b).is_err());
    assert!(Msg::decode(&Msg::StreamWant { window: 3, ticket: 1, base: None, features: 2 }.encode()).is_err());
    let mut b = Msg::StreamData { window: 3, ticket: 1, slot: 0, len: 1 }.encode();
    b[12] = 2;
    assert!(Msg::decode(&b).is_err());
    let mut b = Msg::StreamDone { slot: 0 }.encode();
    b[4] = 1;
    assert!(Msg::decode(&b).is_err());
    assert!(Msg::StreamEnd { window: 1, ticket: 0, now: None }.from_renderer());
    assert!(!Msg::StreamWant { window: 1, ticket: 0, base: None, features: 0 }.from_renderer());
}

#[test]
fn records_round_trip() {
    for m in samples() {
        assert_eq!(Msg::decode(&m.encode()), Ok(m.clone()), "{m:?}");
    }
}

#[test]
fn a_min_size_out_of_range_is_refused() {
    let mut b = Msg::WindowMinSize { window: 2, width: 1, height: 1 }.encode();
    b[12..16].copy_from_slice(&8193u32.to_le_bytes());
    assert!(Msg::decode(&b).is_err());
}

#[test]
fn a_scale_out_of_range_is_refused() {
    for bad in [0, 499, 4001, u32::MAX] {
        let mut b = Msg::Scale { window: 2, scale_milli: 1000, width: 1, height: 1 }.encode();
        b[8..12].copy_from_slice(&bad.to_le_bytes());
        assert!(Msg::decode(&b).is_err(), "{bad}");
    }
}

/// A scale comes with the window's size at it, which must be one.
#[test]
fn a_scale_carries_a_size_in_range() {
    let m = Msg::Scale { window: 2, scale_milli: 1500, width: 1920, height: 57 };
    assert_eq!(Msg::decode(&m.encode()), Ok(m.clone()));
    for (at, bad) in [(12, 0u32), (16, 0), (12, fresco_split::MAX_WINDOW_DIM + 1), (16, u32::MAX)] {
        let mut b = m.encode();
        b[at..at + 4].copy_from_slice(&bad.to_le_bytes());
        assert!(Msg::decode(&b).is_err(), "{at} {bad}");
    }
}

#[test]
fn titles_are_cut_on_a_char_boundary() {
    let m = Msg::WindowTitle { window: 1, title: format!("{}é", "a".repeat(63)) };
    assert_eq!(Msg::decode(&m.encode()), Ok(Msg::WindowTitle { window: 1, title: "a".repeat(63) }));
}

/// Random bytes and single-byte mutations of valid records: whatever
/// decodes re-encodes to the same bytes (no two encodings of one record,
/// no ignored bytes).
#[test]
fn fuzzed_records_decode_canonically_or_not_at_all() {
    let mut r = Rng(0x5eed);
    let base: Vec<[u8; MSG_BYTES]> = samples().iter().map(Msg::encode).collect();
    let (mut ok, mut refused) = (0, 0);
    for i in 0..200_000 {
        let mut b = base[i % base.len()];
        if i % 7 == 0 {
            for x in b.iter_mut() {
                *x = r.next() as u8;
            }
        } else {
            for _ in 0..1 + r.below(3) {
                b[r.below(MSG_BYTES as u32) as usize] = r.next() as u8;
            }
        }
        match Msg::decode(&b) {
            Ok(m) => {
                assert_eq!(m.encode(), b, "{m:?} is not canonical");
                ok += 1;
            }
            Err(_) => refused += 1,
        }
    }
    assert!(Msg::decode(&[0; MSG_BYTES - 1]).is_err());
    assert!(ok > 1000 && refused > 1000, "{ok} decoded, {refused} refused");
}

#[test]
fn slots_round_trip_fuzz_frames() {
    let mut r = Rng(0xf4b);
    let mut buf = vec![0u8; 1 << 20];
    for i in 0..300 {
        let f = frame(&mut r);
        let (w, h) = (f.header.width, f.header.height);
        if f.header.pitch != w {
            continue;
        }
        slot::write(&mut buf, &f, i).unwrap();
        let (seq, g) = slot::read(&buf, w, h).unwrap_or_else(|e| panic!("{i}: {e}"));
        assert_eq!(seq, i);
        // Bytes, not ==: hostile ops carry NaN.
        use fresco_compute::bytes_of;
        assert_eq!((bytes_of(&g.ops), g.tex, g.texels), (bytes_of(&f.ops), f.tex, f.texels));
        assert_eq!(fresco_compute::bytes_of(&[g.header]), fresco_compute::bytes_of(&[f.header]));
    }
}

/// Corrupt slot bytes anywhere: `read` refuses, or returns a frame that
/// passed validate for the size the broker gave. It never panics.
#[test]
fn hostile_slots_are_refused_or_valid() {
    let mut r = Rng(0xbad5);
    let mut buf = vec![0u8; 256 << 10];
    let (mut ok, mut refused) = (0, 0);
    for _ in 0..3000 {
        let f = frame(&mut r);
        let (w, h) = (f.header.width, f.header.height);
        let _ = slot::write(&mut buf, &f, 1);
        for _ in 0..r.below(6) {
            let at = if r.chance(70) { r.below(96 + 64) } else { r.below(buf.len() as u32) } as usize;
            buf[at] = r.next() as u8;
        }
        let (gw, gh) = if r.chance(85) { (w, h) } else { (1 + r.below(64), 1 + r.below(64)) };
        match slot::read(&buf, gw, gh) {
            Ok((_, g)) => {
                g.validate((gw * gh) as usize).unwrap();
                assert_eq!((g.header.width, g.header.height, g.header.pitch), (gw, gh, gw));
                ok += 1;
            }
            Err(_) => refused += 1,
        }
    }
    assert!(ok > 100 && refused > 100, "{ok} ok, {refused} refused");
}

#[test]
fn a_window_of_another_size_is_refused() {
    let f = fresco_compute::Frame::pack(&Default::default(), 20, 10, 20);
    let mut buf = vec![0u8; 4096];
    slot::write(&mut buf, &f, 0).unwrap();
    assert!(slot::read(&buf, 20, 10).is_ok());
    assert!(slot::read(&buf, 21, 10).is_err());
    let g = fresco_compute::Frame::pack(&Default::default(), 20, 10, 24);
    slot::write(&mut buf, &g, 0).unwrap();
    assert!(slot::read(&buf, 20, 10).is_err(), "pitch is the broker's, not the renderer's");
}

#[test]
fn a_drag_format_must_be_printable_ascii() {
    for bad in ["", "text/plain charset", "tëxt/plain"] {
        let b = Msg::DragFormat { window: 1, format: bad.into() }.encode();
        assert!(Msg::decode(&b).is_err(), "{bad:?}");
    }
    let mut b = Msg::DragBegin { window: 1, drag_id: 1, activation: [1; 16] }.encode();
    b[60] = 1;
    assert!(Msg::decode(&b).is_err(), "bytes past the token");
}
