//! One selected Mail scheduling part and its private return channel.
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    io::{self, Read, Write},
    os::unix::net::UnixStream,
};

pub const MIME: &str = "application/vnd.atrium.mail-invitation-session";
pub const BACKGROUND_OP: u16 = 3;
pub const FILE_MAX: usize = 4 << 20;
pub const REVIEW_SECONDS: u64 = 300;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Delivery {
    pub uid: String,
    pub organizer: String,
    pub sequence: u32,
    pub cancelled: bool,
    pub scope: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<Delivery>,
    pub account: u32,
    pub from: String,
    pub identities: Vec<String>,
    pub verified: bool,
    pub reply_destination_matches: bool,
}
/// A normalized scheduling update from the pinned Mail instance. Routing identity
/// comes from the broker. There is no destination, schedule query or response token.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackgroundUpdate {
    pub source: Source,
    pub proposal: String,
}

pub fn address(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() > 254 {
        return false;
    }
    let mut at_pos = None;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            at_pos = Some(i);
            break;
        }
        i += 1;
    }
    let Some(at) = at_pos else {
        return false;
    };
    let local = &bytes[..at];
    let domain = &bytes[at + 1..];
    !local.is_empty()
        && !domain.is_empty()
        && local
            .iter()
            .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'+' | b'_' | b'-' | b'\''))
        && domain
            .iter()
            .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-'))
}
impl Source {
    pub fn valid(&self) -> bool {
        self.from.len() <= 254
            && !self.from.chars().any(char::is_control)
            && self.identities.len() <= 32
            && self.identities.iter().all(|s| address(s))
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Answer {
    Accept,
    Maybe,
    Decline,
}
impl Answer {
    pub fn partstat(self) -> &'static str {
        match self {
            Self::Accept => "ACCEPTED",
            Self::Maybe => "TENTATIVE",
            Self::Decline => "DECLINED",
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reply {
    /// None for an ordinary meeting, an original RECURRENCE-ID for one date or a THISANDFUTURE range,
    /// or "weekly" with optional COUNT/UNTIL, EXDATE slots and bundled move identifiers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    pub answer: Answer,
    pub attendee: String,
    pub uid: String,
    pub organizer: String,
    pub sequence: u32,
}
pub fn write<T: Serialize>(s: &mut UnixStream, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > 16384 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    s.write_all(&(bytes.len() as u32).to_be_bytes())?;
    s.write_all(&bytes)
}
pub fn read<T: DeserializeOwned>(s: &mut UnixStream) -> io::Result<T> {
    let mut len = [0; 4];
    s.read_exact(&mut len)?;
    let n = u32::from_be_bytes(len) as usize;
    if n > 16384 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; n];
    s.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Bound the entire deposit, including a peer that trickles one byte at a time.
pub fn read_deposit(s: &mut UnixStream) -> io::Result<BackgroundUpdate> {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut fill = |mut buf: &mut [u8]| -> io::Result<()> {
        while !buf.is_empty() {
            let left = deadline
                .checked_duration_since(Instant::now())
                .filter(|v| !v.is_zero())
                .ok_or(io::ErrorKind::TimedOut)?;
            s.set_read_timeout(Some(left))?;
            match s.read(buf) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => buf = &mut buf[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    };
    let mut len = [0; 4];
    fill(&mut len)?;
    let n = u32::from_be_bytes(len) as usize;
    if n > 16384 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; n];
    fill(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_calendar_address_bounds() {
        let raw: [u8; 3] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        for &b in &raw[..len] {
            kani::assume(b < 0x80);
        }
        // SAFETY: all bytes in `raw[..len]` are assumed ASCII (`< 0x80`).
        let s = unsafe { std::str::from_utf8_unchecked(&raw[..len]) };
        if address(s) {
            assert!(s.len() <= 254);
            let mut has_at = false;
            for &b in s.as_bytes() {
                if b == b'@' {
                    has_at = true;
                }
            }
            assert!(has_at);
        }
        assert!(!address("abc"));
        assert!(!address("@d"));
        assert!(!address("a@"));

        let pick: u8 = kani::any();
        let ans = match pick % 3 {
            0 => Answer::Accept,
            1 => Answer::Maybe,
            _ => Answer::Decline,
        };
        assert!(!ans.partstat().is_empty());
    }
}
