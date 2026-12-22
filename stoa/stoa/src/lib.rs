//! # stoa — daemon + client shared bits
//!
//! At S1 the shell lives in `stoad`'s session table, independent of any
//! client, so a dropped client leaves the session running and a later
//! attach resumes the *same* shell — the property `ssh + tmux` can't give
//! (ssh owns the shell's lifetime). The **mint handshake** makes that real
//! over the network:
//!
//! - Each session has its **own UDP port + its own `K_sess`** (a random
//!   32-byte key). The arriving port identifies the session, so `stoad`
//!   knows which key to authenticate with before decoding (the structural
//!   reason the spec gives each session a port, stoa.md §2).
//! - A client obtains `{port, K_sess}` by **minting** over `stoad`'s local
//!   control socket. Run locally that is a direct connect; run as
//!   `ssh host stoa-shell <name>` the mint reply travels back inside the
//!   confidential SSH channel (the mosh handoff, generalized in
//!   aqueduct-remote.md §2). The SSH connection may then drop; the UDP
//!   session is independent.
//!
//! Deferred (spec, not yet here): anchoring `K_sess` in the SSH session id
//! (aqueduct-remote.md §8 open question — needs sshd plumbing we have not
//! verified); the SSP predictor (§3.4); real terminal-grid `StateDiff`
//! (§3.3 — the byte stream is carried raw for now); scrollback (S3).

#![deny(clippy::undocumented_unsafe_blocks)]

use stoa_proto::MsgType;

pub mod link;
pub mod persist;
pub mod predict;

/// Default `stoad` local control socket (where mints happen). Overridable
/// via `$STOA_CTL`. Production uses `/var/run/atrium/stoad.sock`; the dev
/// build uses a per-uid path under the temp dir.
pub fn default_ctl() -> String {
    if let Ok(s) = std::env::var("STOA_CTL") {
        return s;
    }
    // SAFETY: getuid never fails.
    let uid = unsafe { libc::getuid() };
    let tmp = std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".into());
    format!("{}/stoad-{uid}.ctl", tmp.trim_end_matches('/'))
}

/// The detach key in the raw input stream: Ctrl-] (0x1d, telnet-style).
/// Detach is purely client-side — the client just exits; `stoad` keeps the
/// shell running and routes output to wherever the client next speaks from
/// (roaming is automatic). The tmux-style `Ctrl-B d` also detaches.
pub const DETACH_BYTE: u8 = 0x1d;

/// The tmux-style command prefix: Ctrl-B (0x02). A key pressed right after
/// the prefix is a command, not input (`d` detach, `r` redraw, a second
/// Ctrl-B sends a literal Ctrl-B). The window/pane bindings (`c`, `"`, `%`,
/// `0`-`9`, …) land with the multiplexer.
pub const PREFIX_BYTE: u8 = 0x02;

/// Length of a session key in bytes.
pub const KEY_LEN: usize = 32;

/// Datagram carrying raw client→shell keystrokes.
pub const INPUT: MsgType = MsgType::Input;
/// Datagram carrying raw shell→client output (real grid diffs are S2).
pub const OUTPUT: MsgType = MsgType::StateDiff;
/// Datagram carrying a [`Control`] message.
pub const CONTROL: MsgType = MsgType::Control;
/// Empty datagram a client sends first so `stoad` learns its address (and
/// lazily spawns the shell) before any output is produced.
pub const KEEPALIVE: MsgType = MsgType::Keepalive;

/// Control-channel messages (carried in a [`CONTROL`] datagram).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Control {
    /// Server → client: the session's shell exited; nothing to resume.
    Bye,
    /// Client → server: the client's terminal size. Sent as the first
    /// datagram (so the shell spawns at the right size) and again on every
    /// SIGWINCH. stoad applies it to the pty (TIOCSWINSZ → SIGWINCH inside).
    Resize { cols: u16, rows: u16 },
    /// Client → server (Ctrl-B r): re-send the current screen. stoad renders
    /// its grid mirror as a snapshot — repaints a garbled/cleared client.
    Redraw,
    /// Client → server (Ctrl-B c): create a new window, make it active.
    NewWindow,
    /// Client → server (Ctrl-B `<n>`): switch to window `n` (0-based).
    SwitchWindow(u8),
    /// Client → server (Ctrl-B n): switch to the next live window.
    NextWindow,
    /// Client → server (Ctrl-B `[`/`]`): page the scrollback view up/down.
    /// Any keystroke (Input) returns to the live screen.
    ScrollUp,
    ScrollDown,
    /// Client → server (Ctrl-B p): previous live window.
    PrevWindow,
    /// Client → server (Ctrl-B l): the previously-active window (toggle).
    LastWindow,
    /// Client → server (Ctrl-B %): split the active window into two panes
    /// side by side. (Ctrl-B ") splits top/bottom.
    SplitVertical,
    SplitHorizontal,
    /// Client → server (Ctrl-B o): switch to the next pane.
    PaneSwitch,
    /// Client → server (sent once at attach when `$STOA_SYNC` is set): switch
    /// this session's OUTPUT datagrams from raw bytes to encoded `StateDiff`
    /// grid updates (self-healing on a flaky link). Triggers a full repaint.
    SyncMode,
    /// Client → server: an answer to a request that carries the person's
    /// data (a workspace's `arca-pass`, passwords.md §12.2). stoad types it
    /// into the pane that asked only while that pty has ECHO off and ICANON
    /// on ([`quiet`]) and the process group that asked is still in the
    /// foreground ([`foreground`]); otherwise it is dropped, so it can't
    /// land in a shell's line editor or another program's password prompt.
    QuietInput(Vec<u8>),
}

impl Control {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Control::Bye => vec![4],
            Control::Resize { cols, rows } => {
                let mut v = vec![5];
                v.extend_from_slice(&cols.to_be_bytes());
                v.extend_from_slice(&rows.to_be_bytes());
                v
            }
            Control::Redraw => vec![6],
            Control::NewWindow => vec![7],
            Control::SwitchWindow(n) => vec![8, *n],
            Control::NextWindow => vec![9],
            Control::ScrollUp => vec![10],
            Control::ScrollDown => vec![11],
            Control::PrevWindow => vec![12],
            Control::LastWindow => vec![13],
            Control::SplitVertical => vec![14],
            Control::SplitHorizontal => vec![15],
            Control::PaneSwitch => vec![16],
            Control::SyncMode => vec![17],
            Control::QuietInput(b) => {
                let mut v = vec![18];
                v.extend_from_slice(b);
                v
            }
        }
    }
    pub fn decode(payload: &[u8]) -> Option<Control> {
        match payload.first()? {
            4 => Some(Control::Bye),
            5 if payload.len() >= 5 => Some(Control::Resize {
                cols: u16::from_be_bytes([payload[1], payload[2]]),
                rows: u16::from_be_bytes([payload[3], payload[4]]),
            }),
            6 => Some(Control::Redraw),
            7 => Some(Control::NewWindow),
            8 if payload.len() >= 2 => Some(Control::SwitchWindow(payload[1])),
            9 => Some(Control::NextWindow),
            10 => Some(Control::ScrollUp),
            11 => Some(Control::ScrollDown),
            12 => Some(Control::PrevWindow),
            13 => Some(Control::LastWindow),
            14 => Some(Control::SplitVertical),
            15 => Some(Control::SplitHorizontal),
            16 => Some(Control::PaneSwitch),
            17 => Some(Control::SyncMode),
            18 => Some(Control::QuietInput(payload[1..].to_vec())),
            _ => None,
        }
    }
}

/// Whether the terminal on `fd` (a pty, either side) reads a line with
/// nothing echoed: ECHO off and ICANON on, as a script asking for a
/// password, or `arca-pass` waiting for its answer, sets it. A shell's line
/// editor runs with ICANON off, so an answer never becomes a command line.
/// `false` when the modes can't be read.
pub fn quiet(fd: i32) -> bool {
    // SAFETY: an all-zero termios is a valid value for tcgetattr to fill.
    let mut t: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `t` is a live, writable termios; a bad fd returns -1.
    if unsafe { libc::tcgetattr(fd, &mut t) } != 0 {
        return false;
    }
    t.c_lflag & libc::ECHO == 0 && t.c_lflag & libc::ICANON != 0
}

/// The foreground process group of the terminal on `fd` (a pty, either
/// side): who reads it now. An answer meant for one program is typed only
/// while the group that asked still has it (`arca-pass`, passwords.md
/// §12.2).
pub fn foreground(fd: i32) -> Option<i32> {
    // SAFETY: tcgetpgrp reads only; a bad fd returns -1.
    let g = unsafe { libc::tcgetpgrp(fd) };
    (g > 0).then_some(g)
}

/// True if `seq` reveals a lost server→client datagram: the highest seq seen
/// so far is `hi`, and `seq` jumps past `hi + 1`. Used by a grid-sync client
/// to detect a gap and request a full repaint (resync). `None` (first packet)
/// is never a gap; a seq at/below `hi` (reorder/replay) is not a forward gap.
pub fn seq_gap(hi: Option<u32>, seq: u32) -> bool {
    matches!(hi, Some(h) if seq > h.wrapping_add(1))
}

/// Build one wire datagram: stamp `seq`, MAC with `key`.
pub fn seal(key: &[u8], seq: u32, msg_type: MsgType, payload: &[u8]) -> Vec<u8> {
    stoa_proto::Envelope::new(msg_type, seq, payload.to_vec()).encode(key)
}

/// A fresh random session key from the OS CSPRNG (`arc4random_buf`, present
/// in libc on both macOS and FreeBSD; never blocks, always seeded).
pub fn gen_key() -> [u8; KEY_LEN] {
    let mut k = [0u8; KEY_LEN];
    // SAFETY: fills our buffer of KEY_LEN bytes.
    unsafe { libc::arc4random_buf(k.as_mut_ptr() as *mut libc::c_void, k.len()) };
    k
}

/// Lowercase-hex encode.
pub fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(char::from_digit((b >> 4) as u32, 16).unwrap());
        s.push(char::from_digit((b & 0xf) as u32, 16).unwrap());
    }
    s
}

/// Decode two ASCII hex bytes into one byte (`None` on non-hex).
pub(crate) fn hex_byte(hi: u8, lo: u8) -> Option<u8> {
    let nibble = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    Some((nibble(hi)? << 4) | nibble(lo)?)
}

/// Decode lowercase/uppercase hex; `None` on odd length or a non-hex digit.
pub fn from_hex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if s.len() % 2 != 0 {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(s.len() / 2);
    for pair in bytes.chunks(2) {
        out.push(hex_byte(pair[0], pair[1])?);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_round_trips() {
        for c in [
            Control::Bye,
            Control::Resize { cols: 203, rows: 51 },
            Control::Redraw,
            Control::NewWindow,
            Control::SwitchWindow(7),
            Control::NextWindow,
            Control::PrevWindow,
            Control::LastWindow,
            Control::ScrollUp,
            Control::ScrollDown,
            Control::SplitVertical,
            Control::SplitHorizontal,
            Control::PaneSwitch,
            Control::SyncMode,
        ] {
            assert_eq!(Control::decode(&c.encode()), Some(c));
        }
        assert_eq!(Control::decode(&[]), None);
        assert_eq!(Control::decode(&[99]), None);
        assert_eq!(Control::decode(&[5, 0]), None); // truncated Resize
        assert_eq!(Control::decode(&[8]), None); // truncated SwitchWindow
    }

    #[test]
    fn seq_gap_detection() {
        assert!(!seq_gap(None, 0)); // first packet: no baseline, no gap
        assert!(!seq_gap(None, 99));
        assert!(!seq_gap(Some(5), 6)); // in-order: hi+1
        assert!(!seq_gap(Some(5), 5)); // duplicate / same
        assert!(!seq_gap(Some(5), 3)); // reorder / old: not a forward gap
        assert!(seq_gap(Some(5), 7)); // skipped 6 → gap
        assert!(seq_gap(Some(5), 100)); // big jump → gap
    }

    #[test]
    fn hex_round_trips() {
        let k = gen_key();
        let h = to_hex(&k);
        assert_eq!(h.len(), KEY_LEN * 2);
        assert_eq!(from_hex(&h).as_deref(), Some(&k[..]));
    }

    #[test]
    fn hex_rejects_bad() {
        assert_eq!(from_hex("abc"), None); // odd
        assert_eq!(from_hex("zz"), None); // non-hex
    }

    #[test]
    fn keys_differ() {
        assert_ne!(gen_key(), gen_key());
    }
}

#[cfg(test)]
mod w15_tests {
    use crate::persist::valid_component_bytes;
    use crate::predict::{Predictor, MAX_QUEUE};
    use crate::{hex_byte, seq_gap, Control};

    #[test]
    fn hex_component_control_and_predictor_cap_guards() {
        assert_eq!(hex_byte(b'f', b'A'), Some(0xFA));
        assert_eq!(hex_byte(b'0', b'g'), None);
        assert!(!valid_component_bytes(b""));
        assert!(!valid_component_bytes(b"."));
        assert!(!valid_component_bytes(b".."));
        assert!(!valid_component_bytes(b"a/b"));
        assert!(!valid_component_bytes(b"a\0b"));
        assert!(valid_component_bytes(b"win-0"));
        assert!(!seq_gap(Some(u32::MAX), 0));
        assert_eq!(Control::decode(&[5, 1, 2, 3]), None);

        let mut p = Predictor::new();
        for _ in 0..(MAX_QUEUE + 32) {
            let _ = p.on_input(b'a');
        }
        let (out, _) = p.on_output(&vec![b'a'; MAX_QUEUE]);
        assert_eq!(out.len(), MAX_QUEUE);
    }
}

#[cfg(kani)]
mod verification {
    use crate::persist::valid_component_bytes;
    use crate::{hex_byte, seq_gap, Control};

    #[kani::proof]
    fn prove_control_decode_bounds_and_total() {
        let buf: [u8; 6] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let slice = &buf[..len];
        match Control::decode(slice) {
            Some(Control::Resize { cols, rows }) => {
                assert!(len >= 5);
                assert_eq!(buf[0], 5);
                assert_eq!(cols, u16::from_be_bytes([buf[1], buf[2]]));
                assert_eq!(rows, u16::from_be_bytes([buf[3], buf[4]]));
            }
            Some(Control::SwitchWindow(w)) => {
                assert!(len >= 2);
                assert_eq!(buf[0], 8);
                assert_eq!(w, buf[1]);
            }
            Some(_) => {
                assert!(len >= 1 && (4..=18).contains(&buf[0]));
            }
            None => {
                assert!(
                    len == 0
                        || !(4..=18).contains(&buf[0])
                        || (buf[0] == 5 && len < 5)
                        || (buf[0] == 8 && len < 2)
                );
            }
        }
    }

    #[kani::proof]
    fn prove_hex_byte_and_seq_gap_invariants() {
        let hi: u8 = kani::any();
        let lo: u8 = kani::any();
        match hex_byte(hi, lo) {
            Some(_) => {
                assert!(hi.is_ascii_hexdigit() && lo.is_ascii_hexdigit());
            }
            None => {
                assert!(!hi.is_ascii_hexdigit() || !lo.is_ascii_hexdigit());
            }
        }

        let h: u32 = kani::any();
        let seq: u32 = kani::any();
        assert!(!seq_gap(None, seq));
        assert_eq!(seq_gap(Some(h), seq), seq > h.wrapping_add(1));
    }

    #[kani::proof]
    #[kani::unwind(18)]
    fn prove_valid_component_bytes_blocks_traversal_and_nul() {
        let len: usize = kani::any();
        kani::assume(len <= 16);
        let buf: [u8; 16] = kani::any();
        let slice = &buf[..len];
        if valid_component_bytes(slice) {
            assert!(len > 0);
            assert!(slice != b"." && slice != b"..");
            assert!(!slice.contains(&b'/'));
            assert!(!slice.contains(&b'\0'));
        }
    }
}
