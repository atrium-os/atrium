//! Hostile-profile wire protocols for `gpu-brokerd`'s four control sockets
//! (`compositor.sock`, `moderamen.sock`, `memfed.sock`, `status.sock`) per
//! `docs/spec/gpu-brokerd.md` §6–§7.
//!
//! Framing: `[magic: [u8; 4] = b"AGBP"][version: u16 LE = 1][op: u16 LE][len: u32 LE][payload]`.
//! Every frame length, vector count, string length, and TTL is validated BEFORE
//! buffering or acting. Zero `unwrap`/`expect` or unchecked slicing on peer bytes.

use std::io::{self, Read, Write};
use serde::{Deserialize, Serialize};

/// Wire magic opening every `gpu-brokerd` control-plane frame.
pub const WIRE_MAGIC: [u8; 4] = *b"AGBP";
/// Current wire protocol version.
pub const WIRE_VERSION: u16 = 1;
/// Fixed header size in bytes (`magic + version + op + len`).
pub const HEADER_BYTES: usize = 12;
/// Hard ceiling on any control-plane frame payload (16 KiB, spec §7).
pub const MAX_FRAME_BYTES: usize = 16 * 1024;
/// Hard ceiling on `FocusLease` payload (4 KiB, spec §6.1).
pub const MAX_FOCUS_LEASE_BYTES: usize = 4 * 1024;

/// Hard bounds from `docs/spec/gpu-brokerd.md` §7.
pub const FOCUS_TTL_MIN_MS: u32 = 5_000;
pub const FOCUS_TTL_MAX_MS: u32 = 10_000;
pub const MAX_FOCUS_U0: usize = 16;
pub const MAX_FOCUS_U1: usize = 32;
pub const MAX_FOCUS_U2: usize = 64;
pub const MAX_USAGE_ENTRIES: usize = 256;
pub const MAX_JAIL_NAME_LEN: usize = 128;
pub const MAX_ERROR_MSG_LEN: usize = 256;
pub const MAX_STATUS_SUBSCRIBERS: usize = 32;

// Generic reply opcodes
pub const OP_OK: u16 = 0x0001;
pub const OP_ERROR: u16 = 0x0002;

// Compositor control socket (`compositor.sock`)
pub const OP_MINT_COMPOSITOR: u16 = 0x0101;
pub const OP_MINT_F6_CLIENT: u16 = 0x0102;
pub const OP_COMPOSITOR_CAPS: u16 = 0x0103;
pub const OP_MINT_OK: u16 = 0x0104;
pub const OP_COMPOSITOR_CAPS_REPLY: u16 = 0x0105;

// Moderamen federation socket (`moderamen.sock`)
pub const OP_FOCUS_LEASE: u16 = 0x0201;
pub const OP_FOCUS_RELEASE: u16 = 0x0202;

// Memory federation socket (`memfed.sock`)
pub const OP_GET_GPU_MEM_USAGE: u16 = 0x0301;
pub const OP_GPU_MEM_USAGE: u16 = 0x0302;
pub const OP_SET_GPU_QUOTA: u16 = 0x0303;
pub const OP_MEM_PRESSURE: u16 = 0x0304;

// Status & watchdog socket (`status.sock`)
pub const OP_GET_STATUS: u16 = 0x0401;
pub const OP_SUBSCRIBE_STATUS: u16 = 0x0402;
pub const OP_STATUS_EVENT: u16 = 0x0403;
pub const OP_WATCHDOG_PING: u16 = 0xFFFF;
pub const OP_WATCHDOG_PONG: u16 = 0xFFFE;

// Wire error codes
pub const ERR_INVALID: u32 = 1;
pub const ERR_DENIED: u32 = 2;
pub const ERR_BUSY: u32 = 3;
pub const ERR_UNSUPPORTED: u32 = 4;
pub const ERR_INTERNAL: u32 = 5;

/// Decoded control frame header + bounded payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub op: u16,
    pub payload: Vec<u8>,
}

/// Authoritative jail reference carried on `moderamen.sock` / `memfed.sock`
/// (raw kernel `jid`s are never trusted from the wire; broker resolves via
/// `portcullisd` `InstanceSnapshot`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JailRef {
    pub jail_name: String,
    pub jail_gen: u64,
}

impl JailRef {
    pub fn validate(&self) -> io::Result<()> {
        if self.jail_name.is_empty()
            || self.jail_name.len() > MAX_JAIL_NAME_LEN
            || !self
                .jail_name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid jail_name token",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorReply {
    pub code: u32,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MintCompositorReq {
    #[serde(default)]
    pub gpu_index: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MintF6ClientReq {
    pub app_uid: u32,
    #[serde(default)]
    pub app_jid: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MintOkReply {
    pub gpu_index: u32,
    pub proven_isolation: bool,
    pub isa_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompositorGpuInfo {
    pub gpu_index: u32,
    pub proven_isolation: bool,
    pub vram_bytes: u64,
    pub isa_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompositorCapsReply {
    pub gpus: Vec<CompositorGpuInfo>,
}

/// `moderamend` -> `gpu-brokerd` GPU focus lease (spec §6.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuFocusLease {
    pub lease_id: u64,
    pub ttl_ms: u32,
    #[serde(default)]
    pub active_u0: Vec<JailRef>,
    #[serde(default)]
    pub companions_u1: Vec<JailRef>,
    #[serde(default)]
    pub occluded_u2: Vec<JailRef>,
    #[serde(default)]
    pub posture_hint: u8,
    #[serde(default)]
    pub target_period_us: u64,
    #[serde(default)]
    pub evict_background_vram_bytes: u64,
}

impl GpuFocusLease {
    pub fn validate(&self) -> io::Result<()> {
        if self.ttl_ms < FOCUS_TTL_MIN_MS || self.ttl_ms > FOCUS_TTL_MAX_MS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "FocusLease ttl_ms out of [5000, 10000] range",
            ));
        }
        if self.posture_hint > 10 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "FocusLease posture_hint out of 0..=10 range",
            ));
        }
        if self.active_u0.len() > MAX_FOCUS_U0
            || self.companions_u1.len() > MAX_FOCUS_U1
            || self.occluded_u2.len() > MAX_FOCUS_U2
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "FocusLease jail list exceeds tier cap",
            ));
        }
        for r in self
            .active_u0
            .iter()
            .chain(self.companions_u1.iter())
            .chain(self.occluded_u2.iter())
        {
            r.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuFocusRelease {
    pub lease_id: u64,
}

/// Unified APU & discrete GPU memory usage entry exported to `memfed`/`memoryd` (§6.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuMemUsageEntry {
    pub jail_name: String,
    pub jail_gen: u64,
    pub vram_bytes: u64,
    pub system_bytes: u64,
    pub pinned_bytes: u64,
    pub reclaimable_bytes: u64,
    pub active_queues: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuMemUsageReply {
    pub total_gpu_system_bytes: u64,
    pub total_gpu_vram_bytes: u64,
    pub entries: Vec<GpuMemUsageEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetGpuQuotaReq {
    pub jail_name: String,
    pub jail_gen: u64,
    pub system_bytes_cap: u64,
    #[serde(default)]
    pub vram_bytes_cap: u64,
}

impl SetGpuQuotaReq {
    pub fn validate(&self) -> io::Result<()> {
        JailRef {
            jail_name: self.jail_name.clone(),
            jail_gen: self.jail_gen,
        }
        .validate()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemPressureLevel {
    Trim,
    EvictOccluded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemPressureReq {
    /// Empty `jail_name` signals a system-wide background reclaim (e.g. from
    /// `memfed` / `memoryd` global RAM pressure); non-empty targets a single jail.
    #[serde(default)]
    pub jail_name: String,
    #[serde(default)]
    pub jail_gen: u64,
    pub level: MemPressureLevel,
    pub target_reclaim_bytes: u64,
}

impl MemPressureReq {
    pub fn validate(&self) -> io::Result<()> {
        if self.jail_name.is_empty() {
            return Ok(());
        }
        JailRef {
            jail_name: self.jail_name.clone(),
            jail_gen: self.jail_gen,
        }
        .validate()
    }
}

/// Reply payload on `OP_OK` for `OP_MEM_PRESSURE` reporting actual freed VRAM bytes
/// and whether VRAM eviction is supported on the attached GPU(s) (Finding 8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemPressureReply {
    pub freed_bytes: u64,
    pub unsupported: bool,
}

/// Coarse 2-bit thermal headroom tier (side-channel safe, <= 1 Hz; spec §6.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[repr(u8)]
pub enum ThermalTier {
    Nominal = 0,
    Warm = 1,
    Throttling = 2,
    Critical = 3,
}

/// Status event pushed on `status.sock` (`opifexd` background AOT pause, spec §6.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerStatus {
    pub compile_paused: bool,
    pub active_high_perf_sessions: u32,
    pub thermal_tier: u8,
    pub proven_gpus: u32,
    pub active_executors: u32,
    pub hmac_key_gen: u64,
}

/// Maximum valid `TargetBudget::target_frame_us` (1 second = 1 Hz floor).
pub const MAX_TARGET_FRAME_US: u32 = 1_000_000;

/// Compact per-session budget hint derived from `/var/db/atrium/<user>/gpu-policy.toml` (§6.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetBudget {
    /// Target frame period in microseconds (`0` = Match Display / VRR).
    pub target_frame_us: u32,
    /// `0` = Fidelity, `1` = Balanced, `2` = Responsive, `3` = Fixed.
    pub quality_bias: u8,
    /// Coarse 2-bit thermal headroom (`ThermalTier as u8`).
    pub thermal_headroom_tier: u8,
}

/// Encode a control-plane frame, enforcing `MAX_FRAME_BYTES`.
pub fn encode_frame(op: u16, payload: &[u8]) -> io::Result<Vec<u8>> {
    if payload.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "control frame payload exceeds 16 KiB limit",
        ));
    }
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame length overflow"))?;
    let mut out = Vec::with_capacity(HEADER_BYTES + payload.len());
    out.extend_from_slice(&WIRE_MAGIC);
    out.extend_from_slice(&WIRE_VERSION.to_le_bytes());
    out.extend_from_slice(&op.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

/// Encode a JSON payload inside a framed control message.
pub fn encode_json_frame<T: Serialize>(op: u16, msg: &T) -> io::Result<Vec<u8>> {
    let payload = serde_json::to_vec(msg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("json encode: {e}")))?;
    encode_frame(op, &payload)
}

/// Write a framed control message to `w`.
pub fn write_frame<W: Write>(w: &mut W, op: u16, payload: &[u8]) -> io::Result<()> {
    let bytes = encode_frame(op, payload)?;
    w.write_all(&bytes)
}

/// Write a JSON-encoded control frame to `w`.
pub fn write_json_frame<W: Write, T: Serialize>(w: &mut W, op: u16, msg: &T) -> io::Result<()> {
    let bytes = encode_json_frame(op, msg)?;
    w.write_all(&bytes)
}

/// Write a bounded `OP_ERROR` frame to `w`.
pub fn write_error<W: Write>(w: &mut W, code: u32, message: &str) -> io::Result<()> {
    let mut msg = message.to_string();
    if msg.len() > MAX_ERROR_MSG_LEN {
        msg.truncate(MAX_ERROR_MSG_LEN);
    }
    write_json_frame(w, OP_ERROR, &ErrorReply { code, message: msg })
}

/// Decode a single control-plane frame from an arbitrary byte slice (hostile input safe).
pub fn decode_frame_slice(buf: &[u8]) -> io::Result<(Frame, usize)> {
    if buf.len() < HEADER_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated frame header",
        ));
    }
    if buf[0..4] != WIRE_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bad control frame magic",
        ));
    }
    let version = u16::from_le_bytes([buf[4], buf[5]]);
    if version != WIRE_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported control frame version",
        ));
    }
    let op = u16::from_le_bytes([buf[6], buf[7]]);
    let len = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "control frame payload exceeds 16 KiB bound",
        ));
    }
    let total = HEADER_BYTES
        .checked_add(len)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "frame size overflow"))?;
    if buf.len() < total {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated frame payload",
        ));
    }
    let payload = buf[HEADER_BYTES..total].to_vec();
    Ok((Frame { op, payload }, total))
}

/// Read one bounded control frame from `r`. Rejects oversized lengths BEFORE allocating.
pub fn read_frame<R: Read>(r: &mut R) -> io::Result<Frame> {
    let mut hdr = [0u8; HEADER_BYTES];
    r.read_exact(&mut hdr)?;
    if hdr[0..4] != WIRE_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bad control frame magic",
        ));
    }
    let version = u16::from_le_bytes([hdr[4], hdr[5]]);
    if version != WIRE_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported control frame version",
        ));
    }
    let op = u16::from_le_bytes([hdr[6], hdr[7]]);
    let len = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "control frame payload exceeds 16 KiB bound",
        ));
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        r.read_exact(&mut payload)?;
    }
    Ok(Frame { op, payload })
}

/// Parse a validated `GpuFocusLease` from raw payload bytes (enforces 4 KiB cap + invariants).
pub fn decode_focus_lease(payload: &[u8]) -> io::Result<GpuFocusLease> {
    if payload.len() > MAX_FOCUS_LEASE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "FocusLease payload exceeds 4 KiB bound",
        ));
    }
    let lease: GpuFocusLease = serde_json::from_slice(payload)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("bad FocusLease: {e}")))?;
    lease.validate()?;
    Ok(lease)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn frame_roundtrip_and_watchdog_exact_bytes() {
        let ping = encode_frame(OP_WATCHDOG_PING, &[]).expect("ping encode");
        assert_eq!(
            ping,
            [b'A', b'G', b'B', b'P', 1, 0, 0xFF, 0xFF, 0, 0, 0, 0]
        );
        let pong = encode_frame(OP_WATCHDOG_PONG, &[]).expect("pong encode");
        assert_eq!(
            pong,
            [b'A', b'G', b'B', b'P', 1, 0, 0xFE, 0xFF, 0, 0, 0, 0]
        );
        let mut cur = Cursor::new(ping);
        let decoded = read_frame(&mut cur).expect("ping decode");
        assert_eq!(decoded.op, OP_WATCHDOG_PING);
        assert!(decoded.payload.is_empty());
    }

    #[test]
    fn rejects_oversized_malformed_and_truncated_frames() {
        // Oversized length (16 KiB + 1) rejected before allocating payload.
        let mut bad = Vec::new();
        bad.extend_from_slice(&WIRE_MAGIC);
        bad.extend_from_slice(&WIRE_VERSION.to_le_bytes());
        bad.extend_from_slice(&OP_GET_STATUS.to_le_bytes());
        bad.extend_from_slice(&((MAX_FRAME_BYTES as u32) + 1).to_le_bytes());
        assert!(read_frame(&mut Cursor::new(&bad)).is_err());
        assert!(decode_frame_slice(&bad).is_err());

        // Bad magic
        let mut bad_magic = bad.clone();
        bad_magic[0] = b'X';
        bad_magic[8..12].copy_from_slice(&0u32.to_le_bytes());
        assert!(read_frame(&mut Cursor::new(&bad_magic)).is_err());

        // Bad version
        let mut bad_ver = bad.clone();
        bad_ver[4..6].copy_from_slice(&2u16.to_le_bytes());
        bad_ver[8..12].copy_from_slice(&0u32.to_le_bytes());
        assert!(read_frame(&mut Cursor::new(&bad_ver)).is_err());

        // Truncated header & payload
        assert!(read_frame(&mut Cursor::new(&[b'A', b'G', b'B'])).is_err());
        let mut trunc = Vec::new();
        trunc.extend_from_slice(&WIRE_MAGIC);
        trunc.extend_from_slice(&WIRE_VERSION.to_le_bytes());
        trunc.extend_from_slice(&OP_GET_STATUS.to_le_bytes());
        trunc.extend_from_slice(&10u32.to_le_bytes());
        trunc.extend_from_slice(&[1, 2, 3]);
        assert!(read_frame(&mut Cursor::new(&trunc)).is_err());
    }

    #[test]
    fn focus_lease_bounds_and_hostile_corpus() {
        let valid = GpuFocusLease {
            lease_id: 7,
            ttl_ms: 8_000,
            active_u0: vec![JailRef {
                jail_name: "app-game-1".into(),
                jail_gen: 42,
            }],
            companions_u1: vec![],
            occluded_u2: vec![],
            posture_hint: 8,
            target_period_us: 16_666,
            evict_background_vram_bytes: 0,
        };
        let enc = serde_json::to_vec(&valid).expect("encode valid");
        assert_eq!(decode_focus_lease(&enc).expect("decode valid"), valid);

        // TTL below min (4999) and above max (10001) rejected.
        let mut low_ttl = valid.clone();
        low_ttl.ttl_ms = 4_999;
        assert!(decode_focus_lease(&serde_json::to_vec(&low_ttl).unwrap()).is_err());
        let mut hi_ttl = valid.clone();
        hi_ttl.ttl_ms = 10_001;
        assert!(decode_focus_lease(&serde_json::to_vec(&hi_ttl).unwrap()).is_err());

        // Posture > 10 rejected.
        let mut bad_posture = valid.clone();
        bad_posture.posture_hint = 11;
        assert!(decode_focus_lease(&serde_json::to_vec(&bad_posture).unwrap()).is_err());

        // U0 overflow (> 16) rejected.
        let mut too_many = valid.clone();
        too_many.active_u0 = (0..=MAX_FOCUS_U0)
            .map(|i| JailRef {
                jail_name: format!("app-{i}"),
                jail_gen: i as u64,
            })
            .collect();
        assert!(decode_focus_lease(&serde_json::to_vec(&too_many).unwrap()).is_err());

        // Jail name with path traversal or whitespace rejected.
        for bad_name in ["", "../etc", "a/b", "app name", "jail:1", &("a".repeat(129))] {
            let r = JailRef {
                jail_name: bad_name.into(),
                jail_gen: 1,
            };
            assert!(r.validate().is_err(), "expected rejection for {bad_name:?}");
        }

        // Oversized > 4 KiB payload rejected before JSON parse.
        let huge = vec![b' '; MAX_FOCUS_LEASE_BYTES + 1];
        assert!(decode_focus_lease(&huge).is_err());
    }

    #[test]
    fn fuzz_arbitrary_bytes_never_panic() {
        let mut seed: u64 = 0x517cc1b727220a95;
        for len in 0..256 {
            let mut buf = vec![0u8; len];
            for b in &mut buf {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                *b = (seed >> 32) as u8;
            }
            let _ = decode_frame_slice(&buf);
            let _ = decode_focus_lease(&buf);
        }
    }
}
