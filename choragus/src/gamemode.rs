//! Game Mode audio policy helpers & control wire (`docs/spec/game-mode.md` §5, §11, §12.1).
//!
//! Speaks `[u32 LE len][UTF-8 JSON]` (bounded by [`MAX_FRAME_BYTES`] before
//! allocation) on `/atrium/sockets/audio-gamemode/audio-gamemode.sock`, strictly
//! authenticated by peer UID (`_moderamen`, `65059`).
//!
//! `choragusd` never opens, reopens, or modifies `/dev/dsp` or OSS fragments;
//! Game Mode dynamically adjusts only per-stream client ring fill targets
//! and protects the game's streams from background Communication ducking,
//! bound to both socket `EOF` and a `5–10 s` refreshable TTL.

use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

/// Default Game Mode socket directory name under `/atrium/sockets`.
pub const DEFAULT_GAMEMODE_SOCKET_NAME: &str = "audio-gamemode";

/// Default `_moderamen` system UID permitted to query companions and hold leases.
pub const DEFAULT_MODERAMEN_UID: u32 = 65_059;

/// Maximum JSON wire frame size in bytes, checked before allocation.
pub const MAX_FRAME_BYTES: usize = 16_384;

/// Minimum Game Mode lease TTL in milliseconds (`5 s`).
pub const MIN_TTL_MS: u64 = 5_000;

/// Maximum Game Mode lease TTL in milliseconds (`10 s`).
pub const MAX_TTL_MS: u64 = 10_000;

/// Default Game Mode lease TTL in milliseconds when caller passes `0`.
pub const DEFAULT_TTL_MS: u64 = 8_000;

/// Maximum concurrent Game Mode holds tracked by `choragusd`.
pub const MAX_LEASES: usize = 16;

/// Maximum active same-owner companion UIDs returned in one response.
pub const MAX_COMPANION_UIDS: usize = 64;

/// Maximum accepted owner username length.
const MAX_OWNER_BYTES: usize = 64;

/// Request from `_moderamen` to `choragusd` over `audio-gamemode.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    QueryCompanions {
        owner: String,
        #[serde(default)]
        exclude_uid: Option<u32>,
    },
    AcquireLease {
        lease_id: u64,
        owner: String,
        game_uid: u32,
        #[serde(default)]
        ttl_ms: u64,
    },
    RefreshLease {
        lease_id: u64,
        owner: String,
        game_uid: u32,
        #[serde(default)]
        ttl_ms: u64,
    },
    ReleaseLease {
        lease_id: u64,
        owner: String,
    },
}

/// Reply from `choragusd` to `_moderamen` over `audio-gamemode.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reply {
    Companions {
        owner: String,
        companion_uids: Vec<u32>,
    },
    LeaseOk {
        lease_id: u64,
        expires_in_ms: u64,
        affected_streams: usize,
        target_fill_frames: u64,
    },
    Released {
        lease_id: u64,
    },
    Denied {
        reason: String,
    },
}

/// Per-stream Game Mode lease state held inside `choragusd`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameModeHold {
    pub lease_id: u64,
    pub conn_id: u64,
    pub owner: String,
    pub game_uid: u32,
    pub expires_at: Instant,
}

impl GameModeHold {
    pub fn is_expired(&self, now: Instant) -> bool {
        now >= self.expires_at
    }
}

/// Validate an owner username token: non-empty, ASCII `[a-zA-Z0-9_.-]`, bounded,
/// and never `"*"` (`SYSTEM_USER`).
pub fn valid_owner(owner: &str) -> bool {
    !owner.is_empty()
        && owner.len() <= MAX_OWNER_BYTES
        && owner != "*"
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Clamp requested TTL into `[MIN_TTL_MS, MAX_TTL_MS]`, defaulting `0` to [`DEFAULT_TTL_MS`].
pub fn clamp_ttl_ms(ttl_ms: u64) -> u64 {
    if ttl_ms == 0 {
        DEFAULT_TTL_MS
    } else {
        ttl_ms.clamp(MIN_TTL_MS, MAX_TTL_MS)
    }
}

/// Baseline client ring fill target in frames for a stream's requested buffer.
pub fn baseline_target_fill_frames(rate: u32, buffer_ms: u32, ring_frames: u64) -> u64 {
    let want = u64::from(rate)
        .saturating_mul(u64::from(buffer_ms))
        .div_ceil(1000)
        .max(1);
    want.min(ring_frames.max(1))
}

/// Tightened low-latency per-stream client ring fill target during Game Mode
/// (2 periods at the stream's rate, never exceeding `baseline_frames` or `ring_frames`).
pub fn gamemode_target_fill_frames(
    rate: u32,
    base_period_frames: u32,
    baseline_frames: u64,
    ring_frames: u64,
) -> u64 {
    let scale = (rate as u64).div_ceil(48_000).max(1).next_power_of_two();
    let period = u64::from(base_period_frames.max(1)).saturating_mul(scale);
    let low_latency = period.saturating_mul(2);
    let cap = baseline_frames.min(ring_frames).max(1);
    low_latency.min(cap).max(period.min(cap))
}

/// Validate a little-endian 4-byte frame length header before allocation.
pub(crate) fn checked_frame_len(hdr: [u8; 4]) -> Option<usize> {
    let len = u32::from_le_bytes(hdr) as usize;
    (1..=MAX_FRAME_BYTES).contains(&len).then_some(len)
}

/// Read one `[u32 LE len][UTF-8 JSON]` frame, checking [`MAX_FRAME_BYTES`] before allocating.
pub fn read_frame<R: Read>(r: &mut R) -> io::Result<Vec<u8>> {
    let mut hdr = [0u8; 4];
    r.read_exact(&mut hdr)?;
    let len = checked_frame_len(hdr).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "gamemode frame out of bounds",
        )
    })?;
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

/// Write one `[u32 LE len][UTF-8 JSON]` frame, enforcing [`MAX_FRAME_BYTES`].
pub fn write_frame<W: Write>(w: &mut W, payload: &[u8]) -> io::Result<()> {
    if payload.is_empty() || payload.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "gamemode frame exceeds limit",
        ));
    }
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame len overflow"))?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(payload)?;
    Ok(())
}

pub fn send_msg<W: Write, T: Serialize>(w: &mut W, msg: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec(msg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    write_frame(w, &bytes)
}

pub fn recv_msg<R: Read, T: for<'de> Deserialize<'de>>(r: &mut R) -> io::Result<T> {
    let bytes = read_frame(r)?;
    serde_json::from_slice(&bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

/// Convenience duration helper for tests and daemon TTL tracking.
pub fn ttl_duration(ttl_ms: u64) -> Duration {
    Duration::from_millis(clamp_ttl_ms(ttl_ms))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn framing_rejects_oversize_and_zero_before_allocating() {
        let mut huge = ((MAX_FRAME_BYTES as u32) + 1).to_le_bytes().to_vec();
        huge.extend_from_slice(b"{}");
        assert!(read_frame(&mut Cursor::new(huge)).is_err());

        let zero = 0u32.to_le_bytes();
        assert!(read_frame(&mut Cursor::new(zero)).is_err());

        let req = Request::QueryCompanions {
            owner: "alice".into(),
            exclude_uid: Some(50_001),
        };
        let mut wire = Vec::new();
        send_msg(&mut wire, &req).unwrap();
        let decoded: Request = recv_msg(&mut Cursor::new(wire)).unwrap();
        assert_eq!(decoded, req);
    }

    #[test]
    fn ring_fill_target_tightens_without_exceeding_baseline() {
        // 48 kHz, 50 ms -> 2400 baseline frames (4096 ring), 128-frame period -> 256 frames.
        let base = baseline_target_fill_frames(48_000, 50, 4096);
        assert_eq!(base, 2400);
        let gm = gamemode_target_fill_frames(48_000, 128, base, 4096);
        assert_eq!(gm, 256);
        assert!(gm < base);

        // If a stream already asked for tiny 10 ms buffer (480 frames), still tightens to 256.
        let small_base = baseline_target_fill_frames(48_000, 10, 512);
        assert_eq!(small_base, 480);
        assert_eq!(gamemode_target_fill_frames(48_000, 128, small_base, 512), 256);
    }

    #[test]
    fn owner_validation_rejects_wildcard_and_control_chars() {
        assert!(valid_owner("alice"));
        assert!(valid_owner("alice_1-b.c"));
        assert!(!valid_owner(""));
        assert!(!valid_owner("*"));
        assert!(!valid_owner("alice bob"));
        assert!(!valid_owner("alice\n"));
        assert!(!valid_owner(&"a".repeat(MAX_OWNER_BYTES + 1)));
    }
}
