//! What the player does in a scene's own window, told to the scene's owner,
//! and what an owner asks about a point of the picture. The window belongs
//! to the worker, so the pointer over it, and after a click the keys, reach
//! the worker and not the owner's window.
//!
//! An owner that wants them asks [`INPUT`] once and is told the picture's
//! size. That answer lets the worker send one batch of events, an `INPUT`
//! message with no flags; each batch the owner takes is followed by an
//! `INPUT` with no flags and no payload, which lets it send the next. So an
//! owner that never asked is never sent any, and one that is busy has at
//! most one batch waiting on its channel.

/// Ask to be told of input, or let the next batch come.
pub const INPUT: u16 = 12;
/// Ask what the accepted scene has at a point of its picture: the point as
/// two `f32`s, answered by [`Hit::to_wire`].
pub const PICK: u16 = 13;

/// The most events a batch carries.
pub const MAX_INPUT_BATCH: usize = 64;
pub const INPUT_BYTES: usize = 16;
/// A pointer dragged out of the window has a place outside the picture,
/// and no further than this.
pub const MAX_INPUT_PLACE: f32 = 1e6;

/// One thing the player did. Places are in the picture's pixels from its
/// top left corner, the centre of the first pixel at one half; the window
/// may be drawn larger or smaller than the picture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Input {
    Pointer { x: f32, y: f32 },
    /// `button` and `modifiers` as Fresco numbers them.
    Button { x: f32, y: f32, button: u8, pressed: bool, modifiers: u8 },
    /// In points of the window, with Fresco's scroll phase.
    Scroll { dx: f32, dy: f32, phase: u8 },
    /// A key by its USB HID usage, while the scene's window has the keys.
    Key { usage: u16, pressed: bool, repeat: bool, modifiers: u8 },
    /// The keys now come to the scene's window, or no longer do.
    Focus { gained: bool },
    /// Events before this one were dropped: nothing is known to be held.
    Lost,
}

impl Input {
    /// Whether every number in it is one the wire carries.
    pub fn valid(&self) -> bool {
        let fits = |v: f32| v.is_finite() && v.abs() <= MAX_INPUT_PLACE;
        match *self {
            Self::Pointer { x, y } | Self::Button { x, y, .. } => fits(x) && fits(y),
            Self::Scroll { dx, dy, .. } => fits(dx) && fits(dy),
            Self::Key { .. } | Self::Focus { .. } | Self::Lost => true,
        }
    }

    pub fn to_wire(&self) -> [u8; INPUT_BYTES] {
        let (kind, state, modifiers, phase, code, a, b) = match *self {
            Self::Pointer { x, y } => (1, 0, 0, 0, 0, x, y),
            Self::Button { x, y, button, pressed, modifiers } => {
                (2, u8::from(pressed), modifiers, 0, u16::from(button), x, y)
            }
            Self::Scroll { dx, dy, phase } => (3, 0, 0, phase, 0, dx, dy),
            Self::Key { usage, pressed, repeat, modifiers } => {
                (4, u8::from(pressed) | u8::from(repeat) << 1, modifiers, 0, usage, 0.0, 0.0)
            }
            Self::Focus { gained } => (5, u8::from(gained), 0, 0, 0, 0.0, 0.0),
            Self::Lost => (6, 0, 0, 0, 0, 0.0, 0.0),
        };
        let ([c0, c1], [a0, a1, a2, a3], [b0, b1, b2, b3]) = (code.to_le_bytes(), a.to_le_bytes(), b.to_le_bytes());
        [kind, state, modifiers, phase, c0, c1, 0, 0, a0, a1, a2, a3, b0, b1, b2, b3]
    }

    /// The event these bytes are, if they are exactly what
    /// [`Input::to_wire`] writes for one.
    pub fn from_wire(bytes: &[u8; INPUT_BYTES]) -> Option<Self> {
        let [kind, state, modifiers, phase, c0, c1, _, _, a0, a1, a2, a3, b0, b1, b2, b3] = *bytes;
        let code = u16::from_le_bytes([c0, c1]);
        let (a, b) = (f32::from_le_bytes([a0, a1, a2, a3]), f32::from_le_bytes([b0, b1, b2, b3]));
        let event = match kind {
            1 => Self::Pointer { x: a, y: b },
            2 => Self::Button { x: a, y: b, button: u8::try_from(code).ok()?, pressed: state & 1 == 1, modifiers },
            3 => Self::Scroll { dx: a, dy: b, phase },
            4 => Self::Key { usage: code, pressed: state & 1 == 1, repeat: state & 2 == 2, modifiers },
            5 => Self::Focus { gained: state & 1 == 1 },
            6 => Self::Lost,
            _ => return None,
        };
        (event.valid() && event.to_wire() == *bytes).then_some(event)
    }
}

/// The events of one batch, or `None` for anything a worker does not send.
pub fn input_batch(payload: &[u8]) -> Option<Vec<Input>> {
    let (events, rest) = payload.as_chunks::<INPUT_BYTES>();
    if !rest.is_empty() || !(1..=MAX_INPUT_BATCH).contains(&events.len()) {
        return None;
    }
    events.iter().map(Input::from_wire).collect()
}

/// What a scene has at a point of its picture: the node drawn there, the
/// row if it is a batch, and how far it is from the eye in metres.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hit {
    pub node: u32,
    pub row: Option<u32>,
    pub distance: f32,
}

pub const HIT_BYTES: usize = 24;

impl Hit {
    /// The version asked about, what is there (0 nothing, 1 a node, 2 a
    /// row of a batch), the node, the row and the distance.
    pub fn to_wire(version: u64, hit: Option<Self>) -> [u8; HIT_BYTES] {
        let (kind, node, row, distance) = match hit {
            None => (0u32, 0, 0, 0.0),
            Some(Self { node, row: None, distance }) => (1, node, 0, distance),
            Some(Self { node, row: Some(row), distance }) => (2, node, row, distance),
        };
        let [v0, v1, v2, v3, v4, v5, v6, v7] = version.to_le_bytes();
        let [k0, k1, k2, k3] = kind.to_le_bytes();
        let [n0, n1, n2, n3] = node.to_le_bytes();
        let [r0, r1, r2, r3] = row.to_le_bytes();
        let [d0, d1, d2, d3] = distance.to_le_bytes();
        [v0, v1, v2, v3, v4, v5, v6, v7, k0, k1, k2, k3, n0, n1, n2, n3, r0, r1, r2, r3, d0, d1, d2, d3]
    }

    pub fn from_wire(bytes: &[u8]) -> Option<(u64, Option<Self>)> {
        let (version, rest) = bytes.split_first_chunk::<8>()?;
        let (words, []) = rest.as_chunks::<4>() else { return None };
        let [kind, node, row, distance] = *words else { return None };
        let [kind, node, row] = [kind, node, row].map(u32::from_le_bytes);
        let distance = f32::from_le_bytes(distance);
        let hit = match kind {
            0 => None,
            1 | 2 if distance.is_finite() && distance > 0.0 => Some(Self { node, row: (kind == 2).then_some(row), distance }),
            _ => return None,
        };
        Some((u64::from_le_bytes(*version), hit))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_and_hits_cross_the_wire_whole_and_nothing_else_is_taken() {
        let events = [
            Input::Pointer { x: 12.5, y: -3.25 },
            Input::Button { x: 1.0, y: 2.0, button: 3, pressed: true, modifiers: 9 },
            Input::Button { x: 1.0, y: 2.0, button: 0, pressed: false, modifiers: 0 },
            Input::Scroll { dx: 0.5, dy: -8.0, phase: 2 },
            Input::Key { usage: 0x1e4, pressed: true, repeat: true, modifiers: 2 },
            Input::Key { usage: 4, pressed: false, repeat: false, modifiers: 0 },
            Input::Focus { gained: true },
            Input::Focus { gained: false },
            Input::Lost,
        ];
        let wire: Vec<u8> = events.iter().flat_map(Input::to_wire).collect();
        assert_eq!(input_batch(&wire).as_deref(), Some(&events[..]));
        // No batch is empty, cut short or past the most.
        assert_eq!(input_batch(&[]), None);
        assert_eq!(input_batch(&wire[..wire.len() - 1]), None);
        let lost = Input::Lost.to_wire();
        assert!(input_batch(&lost.repeat(MAX_INPUT_BATCH)).is_some());
        assert_eq!(input_batch(&lost.repeat(MAX_INPUT_BATCH + 1)), None);
        // A place that is no number or out of range, a kind there is not,
        // and a byte set that its kind does not use.
        for bad in [f32::NAN, f32::INFINITY, 2e6] {
            assert_eq!(Input::from_wire(&Input::Pointer { x: 0.0, y: bad }.to_wire()), None);
        }
        for (at, value) in [(0, 0), (0, 7), (1, 1), (6, 1), (15, 1)] {
            let mut bytes = lost;
            bytes[at] = value;
            assert_eq!(Input::from_wire(&bytes), None, "byte {at} as {value}");
        }

        for hit in [
            None,
            Some(Hit { node: 7, row: None, distance: 2.5 }),
            Some(Hit { node: 9, row: Some(0), distance: 0.25 }),
        ] {
            assert_eq!(Hit::from_wire(&Hit::to_wire(41, hit)), Some((41, hit)));
        }
        let wire = Hit::to_wire(41, Some(Hit { node: 7, row: None, distance: f32::NAN }));
        assert_eq!(Hit::from_wire(&wire), None);
        assert_eq!(Hit::from_wire(&wire[..HIT_BYTES - 1]), None);
        assert_eq!(Hit::from_wire(&[wire.as_slice(), &[0; 4]].concat()), None);
    }
}
