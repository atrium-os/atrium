//! `peregrinus-wire` — FEN1 Fenestra wire protocol framing, codec, and strict validation.
//!
//! Matches the Vaahana Fenestra wire format (`len: u32 LE | tag: u8 | body`,
//! `len = 1 + body.len()`, `MAX_RECORD_BYTES = 16 MiB`). Every untrusted byte
//! buffer is bounds-checked and dimension-checked with checked arithmetic before
//! allocating.

pub mod frame;
pub mod input;
pub mod scene;
pub mod v2;

use std::io::{self, Read, Write};

pub use frame::{
    read_record, try_read_record, write_record, Record, RecordDecoder, WindowHeader,
    WINDOW_HEADER_LEN, WINDOW_MAGIC,
};
pub use input::{focus_cause, Ack, InputEvent, PadState, ACK_LEN, MAX_PADS};
pub use scene::{
    clipboard_record_decode, clipboard_record_encode, cursor_hint, op, pointer_lock_decode,
    pointer_lock_encode, rumble_decode, rumble_encode, Cursor, FrameBegin, GuestSgSeg, MeshTri,
    OpRecord, PixelFormat, SceneOp, ShmSurfaceDesc,
};
pub use v2::{
    app_menu_flags, appearance_scheme, fill_rule, fill_verb, font_close_decode, font_close_encode,
    group_flags, popup_align, popup_close_decode, popup_close_encode, popup_dismiss, popup_side,
    AppMenuItem, AppMenuMessage, AppMenuPicked, AppMenuSection, Appearance, FillPaint, FontOpen,
    FontReply, GlyphInstance, GradientStop, PopupEvent, PopupOpen, PopupPlace, TextMeasure,
    TextMeasureReply, APPEARANCE_LEN, APP_MENU_PICKED_LEN, COLOR_ATLAS_SLOT_XOR, FONT_CLOSE_LEN,
    FONT_REPLY_LEN, GLYPH_COLOR_FLAG, GLYPH_INSTANCE_LEN, GLYPH_RUN_HEADER_LEN, MAX_APP_MENU_ITEMS,
    MAX_APP_MENU_LABEL_BYTES, MAX_APP_MENU_NAME_BYTES, MAX_APP_MENU_SECTIONS,
    MAX_APP_MENU_TITLE_BYTES, MAX_FILL_POINTS, MAX_FILL_STOPS, MAX_FILL_VERBS,
    MAX_FONT_NAME_BYTES, MAX_GLYPH_RUN_GLYPHS, MAX_GROUP_SCALE, MAX_LINEAR_TRANSFORM,
    MAX_SCENE_COORD, MAX_TEXTURE_PERSP_HOMOG_XY, MAX_TEXTURE_PERSP_PROJ, MAX_TEXT_RUN_BYTES,
    MAX_TEXT_SIZE_MILLI, MAX_TEXT_SIZE_PX, MIN_GROUP_SCALE, MIN_TEXTURE_PERSP_DET,
    MIN_TEXTURE_PERSP_W, MIN_TEXT_SIZE_MILLI, MIN_TEXT_SIZE_PX, MIN_TEXTURE_XF_DET,
    NODE_SET_TEXTURE_PERSP_LEN, POPUP_CLOSE_LEN, POPUP_EVENT_LEN, POPUP_OPEN_LEN, POPUP_PLACE_LEN,
    TEXT_MEASURE_REPLY_LEN,
};

/// Maximum record length (`1 + body.len()`): 16 MiB.
pub const MAX_RECORD_BYTES: usize = 16 * 1024 * 1024;

/// Maximum surface width or height in pixels.
pub const MAX_SURFACE_DIM: u32 = 8192;

/// Maximum surface row stride in bytes (`MAX_SURFACE_DIM * 4`).
pub const MAX_STRIDE: u32 = MAX_SURFACE_DIM * 4;

/// Maximum surface backing store size (64 MiB).
pub const MAX_SURFACE_BYTES: usize = 64 * 1024 * 1024;

/// Maximum scatter-gather segments per `SHM_SURFACE` record.
pub const MAX_SG_SEGMENTS: usize = 16_384;

/// Maximum triangles per `NODE_SET_MESH` scene op.
pub const MAX_MESH_TRIANGLES: usize = 16_384;

/// Maximum UTF-8 clipboard payload bytes (1 MiB).
pub const MAX_CLIPBOARD_BYTES: usize = 1024 * 1024;

/// Maximum cursor image dimension per side (256 px).
pub const MAX_CURSOR_SIDE: u16 = 256;

/// `BEGIN.features` flag: retained 2D/3D triangle mesh nodes.
pub const FEATURE_MESH_VIEW: u32 = 1 << 0;
/// `BEGIN.features` flag: local-VM single-pass `ShmSurface` slot extension.
pub const FEATURE_SHM_SURFACE: u32 = 1 << 1;
/// `BEGIN.features` flag: zero-copy exported host GPU resource blob (Vaahana).
pub const FEATURE_GPU_RESOURCE: u32 = 1 << 2;
/// `BEGIN.features` flag: FEN1 v2 retained scenegraph ops (`0x0014..=0x001A`) & font/text RPC.
pub const FEATURE_SCENE_V2: u32 = 1 << 3;
/// `BEGIN.features` flag: FEN1 v2 host-to-guest live appearance push (`TAG_APPEARANCE`).
pub const FEATURE_APPEARANCE: u32 = 1 << 4;
/// `BEGIN.features` flag: FEN1 v2 top-level app menu lifting (`TAG_APP_MENU` <-> `TAG_APP_MENU_PICKED`).
pub const FEATURE_APP_MENU: u32 = 1 << 5;
/// `BEGIN.features` flag: FEN1 v2 compositor-placed popups (`TAG_POPUP_*` <-> `TAG_POPUP_EVENT`).
pub const FEATURE_POPUPS: u32 = 1 << 6;
/// `BEGIN.features` flag: projective 3x3 homography textured quads (`NODE_SET_TEXTURE_PERSP`, `0x001C`).
pub const FEATURE_TEXTURE_PERSP: u32 = 1 << 7;
/// `BEGIN.features` flag: R8 glyph atlas format (`PixelFormat::R8`) and shaped glyph runs (`NODE_SET_GLYPH_RUN`, `0x001B`).
pub const FEATURE_GLYPH_RUN: u32 = 1 << 8;

/// FEN1 record tags (`len: u32 LE | tag: u8 | body`).
pub mod tag {
    pub const BEGIN: u8 = 1;
    pub const OP: u8 = 2;
    pub const BLOB: u8 = 3;
    pub const END: u8 = 4;
    pub const BLOB_LZ4: u8 = 5;
    pub const OPS_LZ4: u8 = 6;
    pub const SHM_SURFACE: u8 = 7;
    pub const WINDOW_CLOSE: u8 = 8;
    pub const CLIPBOARD: u8 = 9;
    pub const CURSOR: u8 = 10;
    pub const POINTER_LOCK: u8 = 11;
    pub const RUMBLE: u8 = 12;
    /// Reserved (Vaahana GPU zero-copy surface).
    pub const GPU_SURFACE: u8 = 13;
    /// Reserved (Vaahana fullscreen toggle).
    pub const FULLSCREEN: u8 = 14;
    /// Reserved (Vaahana shader compilation progress).
    pub const SHADER_PROGRESS: u8 = 15;

    // FEN1 v2 guest-to-host tags.
    pub const FONT_OPEN: u8 = 16;
    pub const FONT_CLOSE: u8 = 17;
    pub const TEXT_MEASURE: u8 = 18;
    pub const POPUP_OPEN: u8 = 19;
    pub const POPUP_PLACE: u8 = 20;
    pub const POPUP_CLOSE: u8 = 21;
    pub const APP_MENU: u8 = 22;

    // Host-to-guest tags.
    pub const ACK: u8 = 0x81;
    pub const INPUT: u8 = 0x82;
    pub const HOST_CLIPBOARD: u8 = 0x83;

    // FEN1 v2 host-to-guest tags.
    pub const APPEARANCE: u8 = 0x84;
    pub const FONT_REPLY: u8 = 0x85;
    pub const TEXT_MEASURE_REPLY: u8 = 0x86;
    pub const POPUP_EVENT: u8 = 0x87;
    pub const APP_MENU_PICKED: u8 = 0x88;
}

/// Errors returned by FEN1 framing, decoding, encoding, or validation.
#[derive(Debug, thiserror::Error)]
pub enum WireError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("record length {0} out of bounds (1..={MAX_RECORD_BYTES})")]
    RecordLength(usize),
    #[error("truncated payload: expected {expected} bytes, got {actual}")]
    Truncated { expected: usize, actual: usize },
    #[error("unexpected payload length {actual}, expected {expected}")]
    LengthMismatch { expected: usize, actual: usize },
    #[error("integer overflow while validating {0}")]
    Overflow(&'static str),
    #[error("invalid FEN1 window magic {0:#x}")]
    InvalidMagic(u32),
    #[error("unknown or unsupported record tag {0:#x}")]
    UnknownTag(u8),
    #[error("invalid field value: {0}")]
    InvalidField(&'static str),
    #[error("invalid UTF-8 in wire payload")]
    InvalidUtf8,
}

/// Decoded guest-to-host FEN1 message.
#[derive(Debug, Clone, PartialEq)]
pub enum GuestMessage {
    Begin(FrameBegin),
    Op(OpRecord),
    Blob(Vec<u8>),
    End { version: u64 },
    ShmSurface(ShmSurfaceDesc),
    WindowClose { window: u32 },
    Clipboard { window: u32, text: String },
    Cursor(Cursor),
    PointerLock { window: u32, on: bool },
    Rumble { pad: u8, low: u16, high: u16 },
    FontOpen(FontOpen),
    FontClose { font_id: u32 },
    TextMeasure(TextMeasure),
    PopupOpen(PopupOpen),
    PopupPlace(PopupPlace),
    PopupClose { popup_id: u32 },
    AppMenu(AppMenuMessage),
}

impl GuestMessage {
    pub fn decode_record(rec: Record) -> Result<Self, WireError> {
        match rec.tag {
            tag::BEGIN => Ok(Self::Begin(FrameBegin::decode(&rec.body)?)),
            tag::OP => Ok(Self::Op(OpRecord::decode(&rec.body)?)),
            tag::BLOB => Ok(Self::Blob(rec.body)),
            tag::END => {
                if rec.body.len() != 8 {
                    return Err(WireError::LengthMismatch {
                        expected: 8,
                        actual: rec.body.len(),
                    });
                }
                Ok(Self::End {
                    version: rd_u64(&rec.body, 0)?,
                })
            }
            tag::SHM_SURFACE => Ok(Self::ShmSurface(ShmSurfaceDesc::decode(&rec.body)?)),
            tag::WINDOW_CLOSE => {
                if rec.body.len() != 4 {
                    return Err(WireError::LengthMismatch {
                        expected: 4,
                        actual: rec.body.len(),
                    });
                }
                Ok(Self::WindowClose {
                    window: rd_u32(&rec.body, 0)?,
                })
            }
            tag::CLIPBOARD => {
                let (window, text) = clipboard_record_decode(&rec.body)?;
                Ok(Self::Clipboard {
                    window,
                    text: text.to_owned(),
                })
            }
            tag::CURSOR => Ok(Self::Cursor(Cursor::decode(&rec.body)?)),
            tag::POINTER_LOCK => {
                let (window, on) = pointer_lock_decode(&rec.body)?;
                Ok(Self::PointerLock { window, on })
            }
            tag::RUMBLE => {
                let (pad, low, high) = rumble_decode(&rec.body)?;
                Ok(Self::Rumble { pad, low, high })
            }
            tag::FONT_OPEN => Ok(Self::FontOpen(FontOpen::decode(&rec.body)?)),
            tag::FONT_CLOSE => Ok(Self::FontClose {
                font_id: font_close_decode(&rec.body)?,
            }),
            tag::TEXT_MEASURE => Ok(Self::TextMeasure(TextMeasure::decode(&rec.body)?)),
            tag::POPUP_OPEN => Ok(Self::PopupOpen(PopupOpen::decode(&rec.body)?)),
            tag::POPUP_PLACE => Ok(Self::PopupPlace(PopupPlace::decode(&rec.body)?)),
            tag::POPUP_CLOSE => Ok(Self::PopupClose {
                popup_id: popup_close_decode(&rec.body)?,
            }),
            tag::APP_MENU => Ok(Self::AppMenu(AppMenuMessage::decode(&rec.body)?)),
            other => Err(WireError::UnknownTag(other)),
        }
    }

    pub fn to_record(&self) -> Result<Record, WireError> {
        match self {
            Self::Begin(b) => {
                b.validate()?;
                Record::new(tag::BEGIN, b.encode())
            }
            Self::Op(op_rec) => Record::new(tag::OP, op_rec.encode()?),
            Self::Blob(bytes) => Record::new(tag::BLOB, bytes.clone()),
            Self::End { version } => Record::new(tag::END, version.to_le_bytes().to_vec()),
            Self::ShmSurface(desc) => Record::new(tag::SHM_SURFACE, desc.encode()?),
            Self::WindowClose { window } => {
                Record::new(tag::WINDOW_CLOSE, window.to_le_bytes().to_vec())
            }
            Self::Clipboard { window, text } => {
                Record::new(tag::CLIPBOARD, clipboard_record_encode(*window, text)?)
            }
            Self::Cursor(c) => Record::new(tag::CURSOR, c.encode()?),
            Self::PointerLock { window, on } => {
                Record::new(tag::POINTER_LOCK, pointer_lock_encode(*window, *on).to_vec())
            }
            Self::Rumble { pad, low, high } => {
                Record::new(tag::RUMBLE, rumble_encode(*pad, *low, *high)?.to_vec())
            }
            Self::FontOpen(f) => Record::new(tag::FONT_OPEN, f.encode()?),
            Self::FontClose { font_id } => {
                Record::new(tag::FONT_CLOSE, font_close_encode(*font_id)?.to_vec())
            }
            Self::TextMeasure(tm) => Record::new(tag::TEXT_MEASURE, tm.encode()?),
            Self::PopupOpen(po) => Record::new(tag::POPUP_OPEN, po.encode()?.to_vec()),
            Self::PopupPlace(pp) => Record::new(tag::POPUP_PLACE, pp.encode()?.to_vec()),
            Self::PopupClose { popup_id } => {
                Record::new(tag::POPUP_CLOSE, popup_close_encode(*popup_id).to_vec())
            }
            Self::AppMenu(am) => Record::new(tag::APP_MENU, am.encode()?),
        }
    }

    pub fn read_from<R: Read>(r: &mut R) -> Result<Option<Self>, WireError> {
        match try_read_record(r)? {
            Some(rec) => Self::decode_record(rec).map(Some),
            None => Ok(None),
        }
    }

    pub fn write_to<W: Write>(&self, w: &mut W) -> Result<(), WireError> {
        let rec = self.to_record()?;
        write_record(w, rec.tag, &rec.body)
    }
}

/// Decoded host-to-guest FEN1 message.
#[derive(Debug, Clone, PartialEq)]
pub enum HostMessage {
    Ack(Ack),
    Input(InputEvent),
    HostClipboard { window: u32, text: String },
    Appearance(Appearance),
    FontReply(FontReply),
    TextMeasureReply(TextMeasureReply),
    PopupEvent(PopupEvent),
    AppMenuPicked(AppMenuPicked),
}

impl HostMessage {
    pub fn decode_record(rec: Record) -> Result<Self, WireError> {
        match rec.tag {
            tag::ACK => Ok(Self::Ack(Ack::decode(&rec.body)?)),
            tag::INPUT => Ok(Self::Input(InputEvent::decode(&rec.body)?)),
            tag::HOST_CLIPBOARD => {
                let (window, text) = clipboard_record_decode(&rec.body)?;
                Ok(Self::HostClipboard {
                    window,
                    text: text.to_owned(),
                })
            }
            tag::APPEARANCE => Ok(Self::Appearance(Appearance::decode(&rec.body)?)),
            tag::FONT_REPLY => Ok(Self::FontReply(FontReply::decode(&rec.body)?)),
            tag::TEXT_MEASURE_REPLY => {
                Ok(Self::TextMeasureReply(TextMeasureReply::decode(&rec.body)?))
            }
            tag::POPUP_EVENT => Ok(Self::PopupEvent(PopupEvent::decode(&rec.body)?)),
            tag::APP_MENU_PICKED => Ok(Self::AppMenuPicked(AppMenuPicked::decode(&rec.body)?)),
            other => Err(WireError::UnknownTag(other)),
        }
    }

    pub fn to_record(&self) -> Result<Record, WireError> {
        match self {
            Self::Ack(a) => Record::new(tag::ACK, a.encode().to_vec()),
            Self::Input(ev) => Record::new(tag::INPUT, ev.encode()?),
            Self::HostClipboard { window, text } => {
                Record::new(tag::HOST_CLIPBOARD, clipboard_record_encode(*window, text)?)
            }
            Self::Appearance(a) => Record::new(tag::APPEARANCE, a.encode()?.to_vec()),
            Self::FontReply(fr) => Record::new(tag::FONT_REPLY, fr.encode().to_vec()),
            Self::TextMeasureReply(tmr) => {
                Record::new(tag::TEXT_MEASURE_REPLY, tmr.encode()?.to_vec())
            }
            Self::PopupEvent(pe) => Record::new(tag::POPUP_EVENT, pe.encode()?.to_vec()),
            Self::AppMenuPicked(amp) => Record::new(tag::APP_MENU_PICKED, amp.encode().to_vec()),
        }
    }

    pub fn read_from<R: Read>(r: &mut R) -> Result<Option<Self>, WireError> {
        match try_read_record(r)? {
            Some(rec) => Self::decode_record(rec).map(Some),
            None => Ok(None),
        }
    }

    pub fn write_to<W: Write>(&self, w: &mut W) -> Result<(), WireError> {
        let rec = self.to_record()?;
        write_record(w, rec.tag, &rec.body)
    }
}

#[inline]
pub(crate) fn rd_u8(b: &[u8], off: usize) -> Result<u8, WireError> {
    b.get(off).copied().ok_or(WireError::Truncated {
        expected: off.saturating_add(1),
        actual: b.len(),
    })
}

#[inline]
pub(crate) fn rd_u16(b: &[u8], off: usize) -> Result<u16, WireError> {
    let end = off.checked_add(2).ok_or(WireError::Overflow("offset"))?;
    let slice = b.get(off..end).ok_or(WireError::Truncated {
        expected: end,
        actual: b.len(),
    })?;
    let arr: [u8; 2] = slice.try_into().map_err(|_| WireError::Truncated {
        expected: end,
        actual: b.len(),
    })?;
    Ok(u16::from_le_bytes(arr))
}

#[inline]
pub(crate) fn rd_i16(b: &[u8], off: usize) -> Result<i16, WireError> {
    let end = off.checked_add(2).ok_or(WireError::Overflow("offset"))?;
    let slice = b.get(off..end).ok_or(WireError::Truncated {
        expected: end,
        actual: b.len(),
    })?;
    let arr: [u8; 2] = slice.try_into().map_err(|_| WireError::Truncated {
        expected: end,
        actual: b.len(),
    })?;
    Ok(i16::from_le_bytes(arr))
}

#[inline]
pub(crate) fn rd_u32(b: &[u8], off: usize) -> Result<u32, WireError> {
    let end = off.checked_add(4).ok_or(WireError::Overflow("offset"))?;
    let slice = b.get(off..end).ok_or(WireError::Truncated {
        expected: end,
        actual: b.len(),
    })?;
    let arr: [u8; 4] = slice.try_into().map_err(|_| WireError::Truncated {
        expected: end,
        actual: b.len(),
    })?;
    Ok(u32::from_le_bytes(arr))
}

#[inline]
pub(crate) fn rd_i32(b: &[u8], off: usize) -> Result<i32, WireError> {
    let end = off.checked_add(4).ok_or(WireError::Overflow("offset"))?;
    let slice = b.get(off..end).ok_or(WireError::Truncated {
        expected: end,
        actual: b.len(),
    })?;
    let arr: [u8; 4] = slice.try_into().map_err(|_| WireError::Truncated {
        expected: end,
        actual: b.len(),
    })?;
    Ok(i32::from_le_bytes(arr))
}

#[inline]
pub(crate) fn rd_u64(b: &[u8], off: usize) -> Result<u64, WireError> {
    let end = off.checked_add(8).ok_or(WireError::Overflow("offset"))?;
    let slice = b.get(off..end).ok_or(WireError::Truncated {
        expected: end,
        actual: b.len(),
    })?;
    let arr: [u8; 8] = slice.try_into().map_err(|_| WireError::Truncated {
        expected: end,
        actual: b.len(),
    })?;
    Ok(u64::from_le_bytes(arr))
}

#[inline]
pub(crate) fn rd_f32(b: &[u8], off: usize) -> Result<f32, WireError> {
    let end = off.checked_add(4).ok_or(WireError::Overflow("offset"))?;
    let slice = b.get(off..end).ok_or(WireError::Truncated {
        expected: end,
        actual: b.len(),
    })?;
    let arr: [u8; 4] = slice.try_into().map_err(|_| WireError::Truncated {
        expected: end,
        actual: b.len(),
    })?;
    Ok(f32::from_le_bytes(arr))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framing_and_window_header_lib_roundtrip() {
        let hdr = WindowHeader { window: 9, epoch: 77 };
        let enc = hdr.encode();
        assert_eq!(WindowHeader::decode(&enc).unwrap(), hdr);
        let mut bad = enc;
        bad[0] ^= 1;
        assert!(matches!(WindowHeader::decode(&bad), Err(WireError::InvalidMagic(_))));

        let msg = GuestMessage::End { version: 42 };
        let rec = msg.to_record().unwrap();
        let bytes = rec.encode().unwrap();
        let mut dec = RecordDecoder::new();
        let mut recs = dec.push(&bytes[..3]).unwrap();
        assert!(recs.is_empty());
        recs = dec.push(&bytes[3..]).unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(GuestMessage::decode_record(recs.pop().unwrap()).unwrap(), msg);
        assert_eq!(dec.buffered_len(), 0);
    }

    #[test]
    fn scene_shm_cursor_clipboard_and_input_lib_checks() {
        let shm = ShmSurfaceDesc {
            slot_id: 2,
            width: 4,
            height: 2,
            stride: 16,
            format: PixelFormat::Bgra8,
            dmg_x: 1,
            dmg_y: 0,
            dmg_w: 3,
            dmg_h: 2,
            segments: vec![GuestSgSeg { gpa: 0x1000, len: 32 }],
        };
        let raw = shm.encode().unwrap();
        assert_eq!(ShmSurfaceDesc::decode(&raw).unwrap(), shm);

        let cur = Cursor {
            window: 1,
            hint: cursor_hint::HAND,
            w: 1,
            h: 1,
            hot: (0, 0),
            pixels: vec![1, 2, 3, 4],
        };
        assert_eq!(Cursor::decode(&cur.encode().unwrap()).unwrap(), cur);

        let cb = clipboard_record_encode(3, "ok").unwrap();
        assert_eq!(clipboard_record_decode(&cb).unwrap(), (3, "ok"));
        assert!(clipboard_record_encode(3, "a\0b").is_err());

        let ev = InputEvent::Resize { window: 3, width: 800, height: 600 };
        assert_eq!(InputEvent::decode(&ev.encode().unwrap()).unwrap(), ev);

        let ack = Ack::Holds { window: 3, epoch: 1, version: 2 };
        assert_eq!(Ack::decode(&ack.encode()).unwrap(), ack);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_frame_begin_roundtrip_and_dim_bounds() {
        let fb = FrameBegin {
            window: kani::any(),
            epoch: kani::any(),
            base: kani::any(),
            version: kani::any(),
            width: kani::any(),
            height: kani::any(),
            features: kani::any(),
        };
        let valid = fb.width >= 1
            && fb.width <= MAX_SURFACE_DIM
            && fb.height >= 1
            && fb.height <= MAX_SURFACE_DIM;
        assert_eq!(fb.validate().is_ok(), valid);
        let enc = fb.encode();
        let dec = FrameBegin::decode(&enc);
        if valid {
            assert_eq!(dec.unwrap(), fb);
        } else {
            assert!(dec.is_err());
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_shm_surface_validation_and_roundtrip() {
        let fmt_u8: u8 = kani::any();
        let format = match PixelFormat::from_u8(fmt_u8) {
            Some(f) => f,
            None => return,
        };
        let desc = ShmSurfaceDesc {
            slot_id: kani::any(),
            width: kani::any(),
            height: kani::any(),
            stride: kani::any(),
            format,
            dmg_x: kani::any(),
            dmg_y: kani::any(),
            dmg_w: kani::any(),
            dmg_h: kani::any(),
            segments: vec![GuestSgSeg {
                gpa: kani::any(),
                len: kani::any(),
            }],
        };
        if let Ok(req) = desc.validate() {
            assert!(desc.width >= 1 && desc.width <= MAX_SURFACE_DIM);
            assert!(desc.height >= 1 && desc.height <= MAX_SURFACE_DIM);
            assert!(desc.stride >= desc.width * 4 && desc.stride <= MAX_STRIDE);
            assert_eq!(desc.stride % 4, 0);
            assert!(desc.dmg_w > 0 && desc.dmg_h > 0);
            assert!(desc.dmg_x + desc.dmg_w <= desc.width);
            assert!(desc.dmg_y + desc.dmg_h <= desc.height);
            assert!(req <= MAX_SURFACE_BYTES);
            let seg = desc.segments[0];
            assert!(seg.len > 0);
            assert!(seg.gpa.checked_add(u64::from(seg.len)).is_some());
            assert!(u64::from(seg.len) >= req as u64);
        }
    }
}
