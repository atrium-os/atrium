//! Host-to-guest FEN1 records: `ACK` (`0x81`) and `INPUT` (`0x82`).

use crate::{rd_f32, rd_i16, rd_u16, rd_u32, rd_u64, rd_u8, WireError, MAX_SURFACE_DIM};

/// Exact byte length of an `ACK` payload (`tag = 0x81`).
pub const ACK_LEN: usize = 21;

/// Maximum number of XInput gamepads (`0..MAX_PADS`).
pub const MAX_PADS: u8 = 4;

/// Focus transition cause matching `fresco_protocol::focus_cause::*`.
pub mod focus_cause {
    pub const UNKNOWN: u8 = 0;
    pub const POINTER: u8 = 1;
    pub const KEYBOARD: u8 = 2;
    pub const PROGRAM: u8 = 3;
    pub const REMOTE: u8 = 4;
    pub const LAST: u8 = REMOTE;
}

/// Host-to-guest frame acknowledgement (`tag = 0x81`, 21 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ack {
    Holds {
        window: u32,
        epoch: u64,
        version: u64,
    },
    Whole {
        window: u32,
    },
}

impl Ack {
    pub fn encode(&self) -> [u8; ACK_LEN] {
        let mut b = [0u8; ACK_LEN];
        match *self {
            Self::Holds {
                window,
                epoch,
                version,
            } => {
                b[0] = 1;
                b[1..5].copy_from_slice(&window.to_le_bytes());
                b[5..13].copy_from_slice(&epoch.to_le_bytes());
                b[13..21].copy_from_slice(&version.to_le_bytes());
            }
            Self::Whole { window } => {
                b[0] = 2;
                b[1..5].copy_from_slice(&window.to_le_bytes());
            }
        }
        b
    }

    pub fn decode(b: &[u8]) -> Result<Self, WireError> {
        if b.len() != ACK_LEN {
            return Err(WireError::LengthMismatch {
                expected: ACK_LEN,
                actual: b.len(),
            });
        }
        let kind = rd_u8(b, 0)?;
        let window = rd_u32(b, 1)?;
        let epoch = rd_u64(b, 5)?;
        let version = rd_u64(b, 13)?;
        match kind {
            1 => Ok(Self::Holds {
                window,
                epoch,
                version,
            }),
            2 => Ok(Self::Whole { window }),
            _ => Err(WireError::InvalidField("unknown Ack tag")),
        }
    }
}

/// XInput-compatible controller state inside [`InputEvent::Pad`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PadState {
    pub index: u8,
    pub connected: bool,
    pub buttons: u16,
    pub lt: u8,
    pub rt: u8,
    pub lx: i16,
    pub ly: i16,
    pub rx: i16,
    pub ry: i16,
}

/// Host-to-guest window-scoped input events (`tag = 0x82`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum InputEvent {
    Key {
        window: u32,
        usage: u16,
        pressed: bool,
        modifiers: u8,
    },
    Motion {
        window: u32,
        x: f32,
        y: f32,
    },
    Button {
        window: u32,
        button: u8,
        pressed: bool,
    },
    Scroll {
        window: u32,
        dx: f32,
        dy: f32,
    },
    Focus {
        window: u32,
        focused: bool,
        cause: u8,
    },
    Resize {
        window: u32,
        width: u32,
        height: u32,
    },
    RelMotion {
        window: u32,
        dx: f32,
        dy: f32,
    },
    Pad {
        window: u32,
        pad: PadState,
    },
}

impl InputEvent {
    pub fn validate(&self) -> Result<(), WireError> {
        match *self {
            Self::Motion { x, y, .. } => {
                if !x.is_finite() || !y.is_finite() {
                    return Err(WireError::InvalidField("non-finite Motion coordinates"));
                }
            }
            Self::RelMotion { dx, dy, .. } => {
                if !dx.is_finite() || !dy.is_finite() {
                    return Err(WireError::InvalidField("non-finite RelMotion delta"));
                }
            }
            Self::Scroll { dx, dy, .. } => {
                if !dx.is_finite() || !dy.is_finite() {
                    return Err(WireError::InvalidField("non-finite Scroll delta"));
                }
            }
            Self::Resize { width, height, .. } => {
                if width > MAX_SURFACE_DIM || height > MAX_SURFACE_DIM {
                    return Err(WireError::InvalidField("Resize dimensions exceed MAX_SURFACE_DIM"));
                }
            }
            Self::Pad { pad, .. } => {
                if pad.index >= MAX_PADS {
                    return Err(WireError::InvalidField("Pad index >= MAX_PADS"));
                }
            }
            Self::Focus { cause, .. } => {
                if cause > focus_cause::LAST {
                    return Err(WireError::InvalidField("unknown focus cause"));
                }
            }
            Self::Key { .. } | Self::Button { .. } => {}
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>, WireError> {
        self.validate()?;
        let mut b = Vec::with_capacity(19);
        match *self {
            Self::Key {
                window,
                usage,
                pressed,
                modifiers,
            } => {
                b.push(1);
                b.extend_from_slice(&window.to_le_bytes());
                b.extend_from_slice(&usage.to_le_bytes());
                b.push(u8::from(pressed));
                b.push(modifiers);
            }
            Self::Motion { window, x, y } => {
                b.push(2);
                b.extend_from_slice(&window.to_le_bytes());
                b.extend_from_slice(&x.to_le_bytes());
                b.extend_from_slice(&y.to_le_bytes());
            }
            Self::Button {
                window,
                button,
                pressed,
            } => {
                b.push(3);
                b.extend_from_slice(&window.to_le_bytes());
                b.push(button);
                b.push(u8::from(pressed));
            }
            Self::Scroll { window, dx, dy } => {
                b.push(4);
                b.extend_from_slice(&window.to_le_bytes());
                b.extend_from_slice(&dx.to_le_bytes());
                b.extend_from_slice(&dy.to_le_bytes());
            }
            Self::Focus {
                window,
                focused,
                cause,
            } => {
                b.push(5);
                b.extend_from_slice(&window.to_le_bytes());
                b.push(u8::from(focused));
                if cause != focus_cause::UNKNOWN {
                    b.push(cause);
                }
            }
            Self::Resize {
                window,
                width,
                height,
            } => {
                b.push(6);
                b.extend_from_slice(&window.to_le_bytes());
                b.extend_from_slice(&width.to_le_bytes());
                b.extend_from_slice(&height.to_le_bytes());
            }
            Self::RelMotion { window, dx, dy } => {
                b.push(7);
                b.extend_from_slice(&window.to_le_bytes());
                b.extend_from_slice(&dx.to_le_bytes());
                b.extend_from_slice(&dy.to_le_bytes());
            }
            Self::Pad { window, pad: p } => {
                b.push(8);
                b.extend_from_slice(&window.to_le_bytes());
                b.push(p.index);
                b.push(u8::from(p.connected));
                b.extend_from_slice(&p.buttons.to_le_bytes());
                b.push(p.lt);
                b.push(p.rt);
                for v in [p.lx, p.ly, p.rx, p.ry] {
                    b.extend_from_slice(&v.to_le_bytes());
                }
            }
        }
        Ok(b)
    }

    pub fn decode(b: &[u8]) -> Result<Self, WireError> {
        let kind = rd_u8(b, 0)?;
        let ev = match kind {
            1 => {
                if b.len() != 9 {
                    return Err(WireError::LengthMismatch {
                        expected: 9,
                        actual: b.len(),
                    });
                }
                let pressed_u8 = rd_u8(b, 7)?;
                if pressed_u8 > 1 {
                    return Err(WireError::InvalidField("Key pressed must be 0 or 1"));
                }
                Self::Key {
                    window: rd_u32(b, 1)?,
                    usage: rd_u16(b, 5)?,
                    pressed: pressed_u8 == 1,
                    modifiers: rd_u8(b, 8)?,
                }
            }
            2 => {
                if b.len() != 13 {
                    return Err(WireError::LengthMismatch {
                        expected: 13,
                        actual: b.len(),
                    });
                }
                Self::Motion {
                    window: rd_u32(b, 1)?,
                    x: rd_f32(b, 5)?,
                    y: rd_f32(b, 9)?,
                }
            }
            3 => {
                if b.len() != 7 {
                    return Err(WireError::LengthMismatch {
                        expected: 7,
                        actual: b.len(),
                    });
                }
                let pressed_u8 = rd_u8(b, 6)?;
                if pressed_u8 > 1 {
                    return Err(WireError::InvalidField("Button pressed must be 0 or 1"));
                }
                Self::Button {
                    window: rd_u32(b, 1)?,
                    button: rd_u8(b, 5)?,
                    pressed: pressed_u8 == 1,
                }
            }
            4 => {
                if b.len() != 13 {
                    return Err(WireError::LengthMismatch {
                        expected: 13,
                        actual: b.len(),
                    });
                }
                Self::Scroll {
                    window: rd_u32(b, 1)?,
                    dx: rd_f32(b, 5)?,
                    dy: rd_f32(b, 9)?,
                }
            }
            5 => {
                if b.len() != 6 && b.len() != 7 {
                    return Err(WireError::LengthMismatch {
                        expected: 7,
                        actual: b.len(),
                    });
                }
                let focused_u8 = rd_u8(b, 5)?;
                if focused_u8 > 1 {
                    return Err(WireError::InvalidField("Focus flag must be 0 or 1"));
                }
                let cause = if b.len() == 7 {
                    rd_u8(b, 6)?
                } else {
                    focus_cause::UNKNOWN
                };
                Self::Focus {
                    window: rd_u32(b, 1)?,
                    focused: focused_u8 == 1,
                    cause,
                }
            }
            6 => {
                if b.len() != 13 {
                    return Err(WireError::LengthMismatch {
                        expected: 13,
                        actual: b.len(),
                    });
                }
                Self::Resize {
                    window: rd_u32(b, 1)?,
                    width: rd_u32(b, 5)?,
                    height: rd_u32(b, 9)?,
                }
            }
            7 => {
                if b.len() != 13 {
                    return Err(WireError::LengthMismatch {
                        expected: 13,
                        actual: b.len(),
                    });
                }
                Self::RelMotion {
                    window: rd_u32(b, 1)?,
                    dx: rd_f32(b, 5)?,
                    dy: rd_f32(b, 9)?,
                }
            }
            8 => {
                if b.len() != 19 {
                    return Err(WireError::LengthMismatch {
                        expected: 19,
                        actual: b.len(),
                    });
                }
                let index = rd_u8(b, 5)?;
                let connected_u8 = rd_u8(b, 6)?;
                if index >= MAX_PADS || connected_u8 > 1 {
                    return Err(WireError::InvalidField("invalid Pad header"));
                }
                Self::Pad {
                    window: rd_u32(b, 1)?,
                    pad: PadState {
                        index,
                        connected: connected_u8 == 1,
                        buttons: rd_u16(b, 7)?,
                        lt: rd_u8(b, 9)?,
                        rt: rd_u8(b, 10)?,
                        lx: rd_i16(b, 11)?,
                        ly: rd_i16(b, 13)?,
                        rx: rd_i16(b, 15)?,
                        ry: rd_i16(b, 17)?,
                    },
                }
            }
            _ => return Err(WireError::InvalidField("unknown InputEvent tag")),
        };
        ev.validate()?;
        Ok(ev)
    }
}
