//! What travels over a session once it is proven (fenestra.md §5, §8.1):
//!
//! - one unidirectional stream per window, opened by the host, starting
//!   with a [`WindowHeader`], then the window's scene stream
//!   (`fresco_render_core::stream` records);
//! - acks from the viewer as datagrams ([`Ack`]): the latest wins, a lost
//!   one is covered by the next;
//! - on the control stream, `Msg::App` bodies of [`Control`].

pub use fenestra_link::chrome;
/// The bounds of a viewer's output (`Control::Output`).
pub use fenestra_link::{OUTPUT_SCALE, OUTPUT_SIDE};
use crate::WireError;

/// `magic u32 | window u32 | epoch u64` at the start of a window stream.
pub const WINDOW_HEADER_LEN: usize = 16;
const WINDOW_MAGIC: u32 = 0x4645_4e31; // "FEN1"

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowHeader {
    /// The host's id for the window, stable for the session.
    pub window: u32,
    /// The window's writer epoch.
    pub epoch: u64,
}

impl WindowHeader {
    pub fn encode(&self) -> [u8; WINDOW_HEADER_LEN] {
        let mut b = [0u8; WINDOW_HEADER_LEN];
        b[0..4].copy_from_slice(&WINDOW_MAGIC.to_le_bytes());
        b[4..8].copy_from_slice(&self.window.to_le_bytes());
        b[8..16].copy_from_slice(&self.epoch.to_le_bytes());
        b
    }

    pub fn decode(b: &[u8; WINDOW_HEADER_LEN]) -> Result<WindowHeader, WireError> {
        decode_window_header(b).ok_or(WireError::Protocol("not a window stream"))
    }
}

pub(crate) fn decode_window_header(b: &[u8; WINDOW_HEADER_LEN]) -> Option<WindowHeader> {
    let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    if u32_at(0) != WINDOW_MAGIC {
        return None;
    }
    let mut e = [0u8; 8];
    e.copy_from_slice(&b[8..16]);
    Some(WindowHeader { window: u32_at(4), epoch: u64::from_le_bytes(e) })
}

pub(crate) fn decode_ack(b: &[u8]) -> Option<Ack> {
    if b.len() != ACK_LEN {
        return None;
    }
    let window = u32::from_le_bytes([b[1], b[2], b[3], b[4]]);
    let mut e = [0u8; 8];
    let mut v = [0u8; 8];
    e.copy_from_slice(&b[5..13]);
    v.copy_from_slice(&b[13..21]);
    match b[0] {
        1 => Some(Ack::Holds { window, epoch: u64::from_le_bytes(e), version: u64::from_le_bytes(v) }),
        2 => Some(Ack::Whole { window }),
        _ => None,
    }
}

/// An ack datagram: `tag u8 | window u32 | epoch u64 | version u64`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ack {
    /// The viewer holds `(epoch, version)` of `window`.
    Holds { window: u32, epoch: u64, version: u64 },
    /// The viewer's copy of `window` is not the host's: send it whole.
    Whole { window: u32 },
}

pub const ACK_LEN: usize = 21;

impl Ack {
    pub fn encode(&self) -> [u8; ACK_LEN] {
        let mut b = [0u8; ACK_LEN];
        match *self {
            Ack::Holds { window, epoch, version } => {
                b[0] = 1;
                b[1..5].copy_from_slice(&window.to_le_bytes());
                b[5..13].copy_from_slice(&epoch.to_le_bytes());
                b[13..21].copy_from_slice(&version.to_le_bytes());
            }
            Ack::Whole { window } => {
                b[0] = 2;
                b[1..5].copy_from_slice(&window.to_le_bytes());
            }
        }
        b
    }

    pub fn decode(b: &[u8]) -> Result<Ack, WireError> {
        if b.len() != ACK_LEN {
            return Err(WireError::Protocol("ack of the wrong length"));
        }
        decode_ack(b).ok_or(WireError::Protocol("unknown ack"))
    }
}

/// Scene-stream feature bit enabling retained 3D meshes (`ATRIUM_CORE_MESH`,
/// `ATRIUM_CORE_MESH_VIEW`) and the extended `BEGIN` feature word.
pub const FEATURE_MESH_VIEW: u32 = 1;
/// Features supported by this host/viewer implementation.
pub const HOST_FEATURES: u32 = FEATURE_MESH_VIEW;

/// Most windows a resume may name.
pub const MAX_RESUME: usize = 64;

/// Most windows a layout may place.
pub const MAX_LAYOUT: usize = 256;
/// The largest screen or window side a layout may give.
pub const MAX_SIDE: u32 = 65536;

/// A window on the host's screen: `(window, x, y, width, height, parent,
/// kind)`; `parent` and `kind` as [`fenestra_link::Placed`]'s.
pub type Placed = (u32, i32, i32, u32, u32, u32, u8);
pub use fenestra_link::placed_kind;

/// Control bodies (inside `Msg::App`): `tag u8`, then fixed fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Control {
    /// Viewer, right after the welcome: what it still holds from an
    /// earlier connection of this session, so the host sends only what
    /// changed since (§12). Empty for a fresh viewer.
    Resume(Vec<(u32, u64, u64)>),
    /// Host: `window` is gone.
    Closed(u32),
    /// Host: the screen's size and where its windows are, bottom to top.
    /// `desktop`: a WM runs on the host and the viewer shows the whole
    /// desktop; else each window is a window of its own on the viewer
    /// (per-app, §3.4).
    Layout { screen: (u32, u32), desktop: bool, windows: Vec<Placed> },
    /// Viewer: input, in the host screen's pixels (whole desktop, §9).
    Input(Input),
    /// Host, whole-desktop sessions: frescod's trusted chrome and the
    /// background (§11.5), drawn above and below the windows.
    Chrome(fenestra_link::chrome::Chrome),
    /// Viewer: the size (device pixels) and scale its remote output should
    /// have (§4.1): its window or screen. Sent on connect and when it
    /// changes.
    Output { width: u32, height: u32, scale_milli: u32 },
    /// Explicit feature capability negotiation inside the authenticated
    /// session (`tag 13 | features u32 LE`). Sent by a capable viewer before
    /// `Resume`, and echoed by the host masked to `viewer & host`.
    Capabilities { features: u32 },
}

/// A viewer's input event (§9).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Input {
    Key { usage: u16, pressed: bool, modifiers: u8 },
    Motion { x: f32, y: f32 },
    Button { button: u8, pressed: bool },
    Scroll { dx: f32, dy: f32 },
    /// Per-app sessions: the pointer to `(x, y)` inside `window`, in its
    /// pixels; buttons and scrolls then go to that window.
    MotionIn { window: u32, x: f32, y: f32 },
    /// Per-app sessions: the person is in `window`; keys go to it.
    Focus { window: u32 },
    /// Per-app sessions: the person resized `window` here (§6.4).
    Resize { window: u32, width: u32, height: u32 },
}

impl Eq for Input {}

impl Control {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = Vec::new();
        match self {
            Control::Resume(w) => {
                b.push(1);
                b.extend_from_slice(&(w.len().min(MAX_RESUME) as u32).to_le_bytes());
                for (win, e, v) in w.iter().take(MAX_RESUME) {
                    b.extend_from_slice(&win.to_le_bytes());
                    b.extend_from_slice(&e.to_le_bytes());
                    b.extend_from_slice(&v.to_le_bytes());
                }
            }
            Control::Closed(w) => {
                b.push(2);
                b.extend_from_slice(&w.to_le_bytes());
            }
            Control::Input(i) => match *i {
                Input::Key { usage, pressed, modifiers } => {
                    b.push(4);
                    b.extend_from_slice(&usage.to_le_bytes());
                    b.push(pressed as u8);
                    b.push(modifiers);
                }
                Input::Motion { x, y } => {
                    b.push(5);
                    b.extend_from_slice(&x.to_le_bytes());
                    b.extend_from_slice(&y.to_le_bytes());
                }
                Input::Button { button, pressed } => {
                    b.push(6);
                    b.push(button);
                    b.push(pressed as u8);
                }
                Input::Scroll { dx, dy } => {
                    b.push(7);
                    b.extend_from_slice(&dx.to_le_bytes());
                    b.extend_from_slice(&dy.to_le_bytes());
                }
                Input::Focus { window } => {
                    b.push(11);
                    b.extend_from_slice(&window.to_le_bytes());
                }
                Input::Resize { window, width, height } => {
                    b.push(12);
                    b.extend_from_slice(&window.to_le_bytes());
                    b.extend_from_slice(&width.to_le_bytes());
                    b.extend_from_slice(&height.to_le_bytes());
                }
                Input::MotionIn { window, x, y } => {
                    b.push(10);
                    b.extend_from_slice(&window.to_le_bytes());
                    b.extend_from_slice(&x.to_le_bytes());
                    b.extend_from_slice(&y.to_le_bytes());
                }
            },
            Control::Output { width, height, scale_milli } => {
                b.push(9);
                b.extend_from_slice(&width.to_le_bytes());
                b.extend_from_slice(&height.to_le_bytes());
                b.extend_from_slice(&scale_milli.to_le_bytes());
            }
            Control::Capabilities { features } => {
                b.push(13);
                b.extend_from_slice(&features.to_le_bytes());
            }
            Control::Chrome(c) => {
                b.push(8);
                b.extend_from_slice(&c.encode());
            }
            Control::Layout { screen, desktop, windows } => {
                b.push(3);
                b.extend_from_slice(&screen.0.to_le_bytes());
                b.extend_from_slice(&screen.1.to_le_bytes());
                b.push(*desktop as u8);
                b.extend_from_slice(&(windows.len().min(MAX_LAYOUT) as u32).to_le_bytes());
                for (w, x, y, wd, ht, parent, kind) in windows.iter().take(MAX_LAYOUT) {
                    b.extend_from_slice(&w.to_le_bytes());
                    b.extend_from_slice(&x.to_le_bytes());
                    b.extend_from_slice(&y.to_le_bytes());
                    b.extend_from_slice(&wd.to_le_bytes());
                    b.extend_from_slice(&ht.to_le_bytes());
                    b.extend_from_slice(&parent.to_le_bytes());
                    b.push(*kind);
                }
            }
        }
        b
    }

    pub fn decode(b: &[u8]) -> Result<Control, WireError> {
        let bad = || WireError::Protocol("bad control body");
        let u32_at = |i: usize| -> Result<u32, WireError> {
            let s = b.get(i..i + 4).ok_or_else(bad)?;
            Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        };
        let u64_at = |i: usize| -> Result<u64, WireError> {
            let s = b.get(i..i + 8).ok_or_else(bad)?;
            let mut a = [0u8; 8];
            a.copy_from_slice(s);
            Ok(u64::from_le_bytes(a))
        };
        match b.first() {
            Some(1) => {
                let n = u32_at(1)? as usize;
                if n > MAX_RESUME || b.len() != 5 + n * 20 {
                    return Err(bad());
                }
                let mut w = Vec::with_capacity(n);
                for i in 0..n {
                    let at = 5 + i * 20;
                    w.push((u32_at(at)?, u64_at(at + 4)?, u64_at(at + 12)?));
                }
                Ok(Control::Resume(w))
            }
            Some(2) if b.len() == 5 => Ok(Control::Closed(u32_at(1)?)),
            Some(4) if b.len() == 5 => {
                let pressed = match b[3] {
                    0 => false,
                    1 => true,
                    _ => return Err(bad()),
                };
                Ok(Control::Input(Input::Key { usage: u16::from_le_bytes([b[1], b[2]]), pressed, modifiers: b[4] }))
            }
            Some(5) | Some(7) if b.len() == 9 => {
                let (x, y) = (f32::from_bits(u32_at(1)?), f32::from_bits(u32_at(5)?));
                if !x.is_finite() || !y.is_finite() {
                    return Err(bad());
                }
                Ok(Control::Input(if b[0] == 5 { Input::Motion { x, y } } else { Input::Scroll { dx: x, dy: y } }))
            }
            Some(6) if b.len() == 3 => {
                let pressed = match b[2] {
                    0 => false,
                    1 => true,
                    _ => return Err(bad()),
                };
                if !(1..=5).contains(&b[1]) {
                    return Err(bad());
                }
                Ok(Control::Input(Input::Button { button: b[1], pressed }))
            }
            Some(3) => {
                let side = |v: u32| if (1..=MAX_SIDE).contains(&v) { Ok(v) } else { Err(bad()) };
                let screen = (side(u32_at(1)?)?, side(u32_at(5)?)?);
                let desktop = match b.get(9) {
                    Some(0) => false,
                    Some(1) => true,
                    _ => return Err(bad()),
                };
                let n = u32_at(10)? as usize;
                if n > MAX_LAYOUT || b.len() != 14 + n * 25 {
                    return Err(bad());
                }
                let mut windows: Vec<Placed> = Vec::with_capacity(n);
                for i in 0..n {
                    let at = 14 + i * 25;
                    let kind = *b.get(at + 24).ok_or_else(bad)?;
                    let p = (u32_at(at)?, u32_at(at + 4)? as i32, u32_at(at + 8)? as i32, side(u32_at(at + 12)?)?, side(u32_at(at + 16)?)?, u32_at(at + 20)?, kind);
                    // Within a screen's reach either way, so offsets between
                    // two placed windows never overflow an i32.
                    if windows.iter().any(|q| q.0 == p.0) || p.1.unsigned_abs() > MAX_SIDE || p.2.unsigned_abs() > MAX_SIDE {
                        return Err(bad());
                    }
                    // A top-level window has no parent; a slot's or pop-up's
                    // is a top-level window placed before it.
                    let parent_ok = match kind {
                        placed_kind::TOP => p.5 == 0,
                        placed_kind::SLOT | placed_kind::POPUP => windows.iter().any(|q| q.0 == p.5 && q.6 == placed_kind::TOP),
                        _ => false,
                    };
                    if !parent_ok {
                        return Err(bad());
                    }
                    windows.push(p);
                }
                Ok(Control::Layout { screen, desktop, windows })
            }
            Some(10) if b.len() == 13 => {
                let (window, x, y) = (u32_at(1)?, f32::from_bits(u32_at(5)?), f32::from_bits(u32_at(9)?));
                let inside = 0.0..MAX_SIDE as f32;
                if !(1..=u32::from(u16::MAX)).contains(&window) || !inside.contains(&x) || !inside.contains(&y) {
                    return Err(bad());
                }
                Ok(Control::Input(Input::MotionIn { window, x, y }))
            }
            Some(11) if b.len() == 5 => {
                let window = u32_at(1)?;
                if !(1..=u32::from(u16::MAX)).contains(&window) {
                    return Err(bad());
                }
                Ok(Control::Input(Input::Focus { window }))
            }
            Some(12) if b.len() == 13 => {
                let (window, width, height) = (u32_at(1)?, u32_at(5)?, u32_at(9)?);
                if !(1..=u32::from(u16::MAX)).contains(&window) || !OUTPUT_SIDE.contains(&width) || !OUTPUT_SIDE.contains(&height) {
                    return Err(bad());
                }
                Ok(Control::Input(Input::Resize { window, width, height }))
            }
            Some(9) if b.len() == 13 => {
                let (width, height, scale_milli) = (u32_at(1)?, u32_at(5)?, u32_at(9)?);
                let side = &OUTPUT_SIDE;
                if !side.contains(&width) || !side.contains(&height) || !OUTPUT_SCALE.contains(&scale_milli) {
                    return Err(bad());
                }
                Ok(Control::Output { width, height, scale_milli })
            }
            Some(13) if b.len() == 5 => Ok(Control::Capabilities { features: u32_at(1)? }),
            Some(8) => fenestra_link::chrome::Chrome::decode(&b[1..]).map(Control::Chrome).map_err(|_| bad()),
            _ => Err(bad()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_header_ack_and_control_roundtrip() {
        let h = WindowHeader { window: 42, epoch: 9 };
        assert_eq!(WindowHeader::decode(&h.encode()).unwrap(), h);
        let mut bad_h = h.encode();
        bad_h[0] ^= 1;
        assert!(WindowHeader::decode(&bad_h).is_err());

        for ack in [
            Ack::Holds { window: 7, epoch: 11, version: 99 },
            Ack::Whole { window: 3 },
        ] {
            assert_eq!(Ack::decode(&ack.encode()).unwrap(), ack);
        }
        assert!(Ack::decode(&[0u8; ACK_LEN - 1]).is_err());
        assert!(Ack::decode(&[9u8; ACK_LEN]).is_err());

        for c in [
            Control::Capabilities { features: HOST_FEATURES },
            Control::Closed(5),
            Control::Output { width: 1280, height: 720, scale_milli: 2000 },
        ] {
            assert_eq!(Control::decode(&c.encode()).unwrap(), c);
        }
        assert!(Control::decode(&[]).is_err());
        assert!(Control::decode(&[99u8]).is_err());
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_window_header_and_ack_roundtrip_and_bounds() {
        let h = WindowHeader { window: kani::any(), epoch: kani::any() };
        assert_eq!(decode_window_header(&h.encode()), Some(h));

        let arbitrary_hdr: [u8; WINDOW_HEADER_LEN] = kani::any();
        let _ = decode_window_header(&arbitrary_hdr);

        let a = if kani::any() {
            Ack::Holds { window: kani::any(), epoch: kani::any(), version: kani::any() }
        } else {
            Ack::Whole { window: kani::any() }
        };
        assert_eq!(decode_ack(&a.encode()), Some(a));

        let arbitrary_ack: [u8; ACK_LEN] = kani::any();
        let ack_len: usize = kani::any();
        kani::assume(ack_len <= ACK_LEN);
        let res = decode_ack(&arbitrary_ack[..ack_len]);
        if ack_len != ACK_LEN || !matches!(arbitrary_ack[0], 1 | 2) {
            assert!(res.is_none());
        } else {
            assert!(res.is_some());
        }
    }
}
