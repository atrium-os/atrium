//! The `bluetooth-control` wire (docs/spec/bluetooth.md §13).
//!
//! One Unix stream socket, `/atrium/sockets/bluetooth-control/control.sock`
//! on Atrium (behind the restricted `bluetooth-control` capability: Curia
//! and the Forum bar), or a path of the admin's choosing on stock FreeBSD
//! (with `vinculum-ctl`). Each message is `u32 LE length | postcard body`,
//! at most [`MAX_MESSAGE`] bytes, as on Lyra's wire.
//!
//! A client sends [`Request`]s and receives [`Event`]s: one reply per
//! request (`Ok`, `Error` or the data asked for), plus unsolicited events
//! (devices found while scanning, connections, pairing progress). A client
//! that says `Hello { agent: true }` is a pairing agent: it draws the
//! prompts. Pairing prompts go only to agents, and with no agent connected
//! every pairing is refused (§7: pairing only while the UI is open).
//!
//! Addresses are shown to this trusted UI (it is where the user picks a
//! device), never to apps (§12).
#![forbid(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]

use serde::{Deserialize, Serialize};

pub const MAX_MESSAGE: usize = 4096;

/// A device address, most significant byte first (as printed), and
/// whether it is random.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Addr {
    pub bytes: [u8; 6],
    pub random: bool,
}

impl std::fmt::Display for Addr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let a = self.bytes;
        write!(f, "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}", a[0], a[1], a[2], a[3], a[4], a[5])?;
        if self.random {
            write!(f, "/r")?;
        }
        Ok(())
    }
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn parse_addr_bytes(b: &[u8]) -> Result<Addr, &'static str> {
    let (hex, random) = if b.len() >= 2 && b[b.len() - 2] == b'/' && b[b.len() - 1] == b'r' {
        (&b[..b.len() - 2], true)
    } else {
        (b, false)
    };
    if hex.len() != 17 {
        let mut colons = 0usize;
        let mut j = 0usize;
        while j < hex.len() {
            if hex[j] == b':' {
                colons += 1;
            }
            j += 1;
        }
        if colons != 5 {
            return Err("address is six hex octets AA:BB:CC:DD:EE:FF[/r]");
        }
        return Err("address octet is two hex digits");
    }
    let mut bytes = [0u8; 6];
    let mut i = 0;
    while i < 6 {
        let base = i * 3;
        if i > 0 && hex[base - 1] != b':' {
            return Err("address is six hex octets AA:BB:CC:DD:EE:FF[/r]");
        }
        let hi = hex_val(hex[base]).ok_or("address octet is two hex digits")?;
        let lo = hex_val(hex[base + 1]).ok_or("address octet is two hex digits")?;
        bytes[i] = (hi << 4) | lo;
        i += 1;
    }
    Ok(Addr { bytes, random })
}

impl std::str::FromStr for Addr {
    type Err = &'static str;
    /// `AA:BB:CC:DD:EE:FF`, with `/r` for a random address.
    fn from_str(s: &str) -> Result<Addr, &'static str> {
        parse_addr_bytes(s.as_bytes())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// First message. `agent`: this client draws pairing prompts.
    Hello { agent: bool },
    Status,
    /// Scan for devices to pair; results arrive as `Found`.
    Scan { on: bool },
    /// Pair a device found by a scan: opens the pairable window (§7),
    /// connects and pairs. Progress: `Prompt`, then `Paired` or
    /// `PairingFailed`.
    Pair { address: Addr },
    /// Connect a bonded device (encrypted with its bond).
    Connect { address: Addr },
    Disconnect { address: Addr },
    /// The bonded devices.
    Devices,
    /// Forget a bond: its key is deleted from the key store.
    Remove { address: Addr },
    /// An agent's answer to `Prompt::Confirm`.
    Confirm { address: Addr, yes: bool },
    /// An agent's answer to `Prompt::EnterPasskey`; None cancels.
    Passkey { address: Addr, passkey: Option<u32> },
    /// `Pair` for a Classic (BR/EDR) device, paged by address: Classic
    /// devices are not found by an LE scan.
    PairClassic { address: Addr },
    /// Bluetooth on or off. Off: every link is dropped, nothing scans,
    /// pages or is let in, and requests that would use the radio are
    /// refused, until it is turned on again; kept across restarts when
    /// vinculumd has a state file.
    Power { on: bool },
    /// Change the recorded audio grant for a Classic bond.
    SetAudio { address: Addr, allowed: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Prompt {
    /// Confirm pairing; `number` is the six digits to compare with the
    /// device's display, None for Just Works.
    Confirm { number: Option<u32> },
    /// Show this passkey; the user types it on the device.
    Display { passkey: u32 },
    /// Ask the user for the passkey the device shows.
    EnterPasskey,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub address: Addr,
    pub identity: Option<Addr>,
    pub name: String,
    pub authenticated: bool,
    pub secure_connections: bool,
    /// Whether the bond may carry keyboard reports (§7).
    pub keyboard_allowed: bool,
    pub connected: bool,
    /// The battery level the device last reported (Battery Service), in
    /// percent; None while not connected or when it has none.
    pub battery: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    Ok,
    Error { why: String },
    /// `powered`: Bluetooth is on (`Power`).
    Status { ready: bool, powered: bool, address: Option<Addr>, scanning: bool, pairable: bool, agents: u32, connections: u32 },
    /// A device the scan saw. `class_of_device` is set for a Classic
    /// (BR/EDR) device found by inquiry, to pair with `PairClassic`; it is
    /// `None` for an LE advertiser (`Pair`).
    Found { address: Addr, name: Option<String>, rssi: i8, class_of_device: Option<u32> },
    Devices { devices: Vec<DeviceInfo> },
    Prompt { address: Addr, prompt: Prompt },
    Paired { address: Addr, authenticated: bool, keyboard_allowed: bool },
    PairingFailed { address: Addr, why: String },
    Connected { address: Addr, encrypted: bool },
    Disconnected { address: Addr, reason: String },
    /// A connected device reported a new battery level, in percent.
    Battery { address: Addr, percent: u8 },
}

/// A name a device gave (advertising, inquiry, Remote Name Request), made
/// safe to show beside other devices' names: control characters (C0, C1)
/// and the bidirectional embeddings, overrides and isolates (U+202A–202E,
/// U+2066–2069), direction marks (U+200E, U+200F, U+061C), line and
/// paragraph separators (U+2028, U+2029) and zero-width characters (U+200B
/// to U+200D, U+2060, U+FEFF) are removed, so a device cannot break or
/// redraw the line it is shown on, hide a character or pose as another;
/// whitespace at the ends is trimmed.
pub(crate) fn is_safe_name_char(c: char) -> bool {
    !c.is_control()
        && !matches!(
            c,
            '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{2060}'
                | '\u{FEFF}'
                | '\u{061C}'
        )
}

pub fn clean_name(name: &str) -> String {
    name.chars().filter(|&c| is_safe_name_char(c)).collect::<String>().trim().to_string()
}

#[derive(Debug, PartialEq, Eq)]
pub enum WireError {
    TooLong,
    Malformed,
}

/// One message, framed.
pub fn encode<T: Serialize>(m: &T) -> Vec<u8> {
    let body = postcard::to_stdvec(m).expect("serialize");
    assert!(body.len() <= MAX_MESSAGE, "message over MAX_MESSAGE");
    let mut out = (body.len() as u32).to_le_bytes().to_vec();
    out.extend_from_slice(&body);
    out
}

/// Accumulates a byte stream and yields whole messages.
#[derive(Debug, Default)]
pub struct Reader {
    buf: Vec<u8>,
}

pub(crate) fn parse_frame_end(buf_len: usize, head: [u8; 4]) -> Result<Option<usize>, WireError> {
    let n = u32::from_le_bytes(head) as usize;
    if n > MAX_MESSAGE {
        return Err(WireError::TooLong);
    }
    let end = 4usize.checked_add(n).ok_or(WireError::TooLong)?;
    if buf_len < end {
        return Ok(None);
    }
    Ok(Some(end))
}

impl Reader {
    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// The next whole message, if one has arrived. An error poisons the
    /// stream: the caller drops the connection.
    pub fn next<T: for<'de> Deserialize<'de>>(&mut self) -> Result<Option<T>, WireError> {
        let Some(head) = self.buf.get(..4) else {
            return Ok(None);
        };
        let hdr = [head[0], head[1], head[2], head[3]];
        let Some(end) = parse_frame_end(self.buf.len(), hdr)? else {
            return Ok(None);
        };
        let m = postcard::from_bytes(&self.buf[4..end]).map_err(|_| WireError::Malformed)?;
        self.buf.drain(..end);
        Ok(Some(m))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_split_and_bounds() {
        let a: Addr = "F0:F1:F2:F3:F4:F5/r".parse().unwrap();
        assert_eq!(a.to_string(), "F0:F1:F2:F3:F4:F5/r");
        assert!("F0:F1".parse::<Addr>().is_err());
        assert!("G0:F1:F2:F3:F4:F5".parse::<Addr>().is_err());
        let msgs = [Request::Hello { agent: true }, Request::Pair { address: a }, Request::Passkey { address: a, passkey: Some(42) }];
        let bytes: Vec<u8> = msgs.iter().flat_map(encode).collect();
        let mut r = Reader::default();
        let mut got = Vec::new();
        for b in bytes.chunks(3) {
            r.push(b);
            while let Some(m) = r.next::<Request>().unwrap() {
                got.push(m);
            }
        }
        assert_eq!(got, msgs);
        let mut r = Reader::default();
        r.push(&(MAX_MESSAGE as u32 + 1).to_le_bytes());
        assert_eq!(r.next::<Request>(), Err(WireError::TooLong));
        let mut r = Reader::default();
        r.push(&[1, 0, 0, 0, 0xFF]);
        assert_eq!(r.next::<Request>(), Err(WireError::Malformed));
    }

    #[test]
    fn names_lose_controls_and_direction_overrides() {
        assert_eq!(clean_name(" Keys\u{202E}draobyek\u{202C}\n"), "Keysdraobyek");
        assert_eq!(clean_name("a\u{2066}b\u{0085}c\u{1b}[2J"), "abc[2J");
        assert_eq!(clean_name("Écouteurs ✓"), "Écouteurs ✓");
        assert_eq!(clean_name("Mo\u{200B}use\u{2028}\u{FEFF}X\u{2029}"), "MouseX");
    }
}

/// One connection represents one authorized remote sink. Signal and AVCTP
/// packets use this stream; MediaReady is followed by a descriptor for outgoing
/// media SDUs.
pub mod audio {
    use serde::{Deserialize, Serialize};

    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub enum FromHost {
        Attach { id: u64, name: String },
        Signal(Vec<u8>),
        MediaReady { mtu: u16 },
        MediaClosed,
        Avctp(Vec<u8>),
    }

    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub enum ToHost {
        Signal(Vec<u8>),
        OpenMedia,
        CloseMedia,
        Avctp(Vec<u8>),
    }
}

#[cfg(kani)]
mod verification {
    use super::{is_safe_name_char, parse_addr_bytes, parse_frame_end, WireError, MAX_MESSAGE};

    #[kani::proof]
    fn prove_parse_frame_end_bounds() {
        let buf_len: usize = kani::any();
        let head: [u8; 4] = kani::any();
        let n = u32::from_le_bytes(head) as usize;
        match parse_frame_end(buf_len, head) {
            Ok(None) => {
                assert!(n <= MAX_MESSAGE && buf_len < 4 + n);
            }
            Ok(Some(end)) => {
                assert!((4..=4 + MAX_MESSAGE).contains(&end) && end <= buf_len);
            }
            Err(e) => {
                assert_eq!(e, WireError::TooLong);
                assert!(n > MAX_MESSAGE);
            }
        }
    }

    #[kani::proof]
    fn prove_is_safe_name_char_blocks_controls_and_bidi() {
        let c: char = kani::any();
        if is_safe_name_char(c) {
            assert!(!c.is_control());
            assert!(c != '\u{202E}' && c != '\u{202A}' && c != '\u{200B}' && c != '\u{FEFF}' && c != '\u{2028}');
        }
    }

    #[kani::proof]
    #[kani::unwind(21)]
    fn prove_parse_addr_bytes_exact_format() {
        let buf: [u8; 19] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        if let Ok(addr) = parse_addr_bytes(&buf[..len]) {
            if addr.random {
                assert_eq!(len, 19);
                assert_eq!(&buf[17..19], b"/r");
            } else {
                assert_eq!(len, 17);
            }
            assert_eq!(buf[2], b':');
            assert_eq!(buf[5], b':');
            assert_eq!(buf[8], b':');
            assert_eq!(buf[11], b':');
            assert_eq!(buf[14], b':');
        }
    }
}
