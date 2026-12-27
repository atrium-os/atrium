//! Lyra audio client bridge for `VAAHANA_AUDIO_SOCK` (`VAUD` v1 -> `lyrad`/`choragusd`).
//!
//! When audio capability is denied (`granted == false`), `VAUD` frames are validated
//! and silently dropped without opening any system audio socket.

use std::io::{self, Read};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use lyra_protocol::client::{Client as LyraClient, Stream as LyraStream};
use lyra_protocol::wire::{Role, StreamParams};

use crate::error::BridgeError;

/// Canonical in-jail Lyra/Choragus socket path.
pub const JAILED_LYRA_SOCKET: &str = "/atrium/sockets/audio/audio.sock";
/// Environment override for the Lyra/Choragus socket path.
pub const LYRA_SOCKET_ENV: &str = "LYRA_SOCKET";
/// Environment variable naming the guest-to-bridge `VAUD` Unix socket path.
pub const VAAHANA_AUDIO_SOCK_ENV: &str = "VAAHANA_AUDIO_SOCK";

pub const VAUD_TAG_HELLO: u8 = 1;
pub const VAUD_TAG_DATA: u8 = 2;
pub const VAUD_MAGIC: [u8; 4] = *b"VAUD";
pub const VAUD_VERSION: u32 = 1;
pub const VAUD_RATE: u32 = 48_000;
pub const VAUD_CHANNELS: u16 = 2;
pub const VAUD_FORMAT_S16: u16 = 1;
pub const VAUD_FRAME_BYTES: usize = 4;
pub const VAUD_MAX_BODY: usize = 64 * 1024;
const VAUD_HELLO_LEN: usize = 16;

/// Decoded `VAUD` v1 record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaudRecord {
    Hello,
    Data(Vec<u8>),
}

/// Check the expected `VAUD` v1 HELLO body (48 kHz, stereo, signed 16-bit LE).
pub fn vaud_hello_body() -> [u8; VAUD_HELLO_LEN] {
    let mut b = [0u8; VAUD_HELLO_LEN];
    b[0..4].copy_from_slice(&VAUD_MAGIC);
    b[4..8].copy_from_slice(&VAUD_VERSION.to_le_bytes());
    b[8..12].copy_from_slice(&VAUD_RATE.to_le_bytes());
    b[12..14].copy_from_slice(&VAUD_CHANNELS.to_le_bytes());
    b[14..16].copy_from_slice(&VAUD_FORMAT_S16.to_le_bytes());
    b
}

/// Encode a `VAUD` v1 record (`len: u32 LE | tag: u8 | body`).
pub fn encode_vaud(rec: &VaudRecord) -> Result<Vec<u8>, BridgeError> {
    let (tag, body): (u8, &[u8]) = match rec {
        VaudRecord::Hello => (VAUD_TAG_HELLO, &vaud_hello_body()[..]),
        VaudRecord::Data(d) => {
            if d.len() > VAUD_MAX_BODY || !d.len().is_multiple_of(VAUD_FRAME_BYTES) {
                return Err(BridgeError::Audio("invalid VAUD data frame length"));
            }
            (VAUD_TAG_DATA, d.as_slice())
        }
    };
    let len = 1usize
        .checked_add(body.len())
        .and_then(|n| u32::try_from(n).ok())
        .ok_or(BridgeError::Overflow("vaud record length"))?;
    let mut out = Vec::with_capacity(4 + 1 + body.len());
    out.extend_from_slice(&len.to_le_bytes());
    out.push(tag);
    out.extend_from_slice(body);
    Ok(out)
}

/// Synchronously read and validate one `VAUD` v1 record from `r`.
/// Returns `Ok(None)` on clean EOF before a record header.
pub fn read_vaud_record<R: Read>(r: &mut R, started: &mut bool) -> Result<Option<VaudRecord>, BridgeError> {
    let mut len_buf = [0u8; 4];
    let mut got = 0usize;
    while got < 4 {
        let dst = len_buf.get_mut(got..).ok_or(BridgeError::Overflow("vaud hdr"))?;
        match r.read(dst) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => {
                return Err(BridgeError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF in VAUD length header",
                )))
            }
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(BridgeError::Io(e)),
        }
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > 1 + VAUD_MAX_BODY {
        return Err(BridgeError::Audio("VAUD record length out of bounds"));
    }
    let mut tag = [0u8; 1];
    r.read_exact(&mut tag)?;
    let body_len = len - 1;
    let mut body = vec![0u8; body_len];
    if body_len > 0 {
        r.read_exact(&mut body)?;
    }
    match tag[0] {
        VAUD_TAG_HELLO => {
            if body.as_slice() != vaud_hello_body() {
                return Err(BridgeError::Audio("VAUD HELLO format mismatch"));
            }
            *started = true;
            Ok(Some(VaudRecord::Hello))
        }
        VAUD_TAG_DATA => {
            if !*started {
                return Err(BridgeError::Audio("VAUD DATA before HELLO"));
            }
            if !body.len().is_multiple_of(VAUD_FRAME_BYTES) {
                return Err(BridgeError::Audio("VAUD DATA not aligned to 4-byte stereo s16 frames"));
            }
            Ok(Some(VaudRecord::Data(body)))
        }
        _ => Err(BridgeError::Audio("unknown VAUD record tag")),
    }
}

/// Sink abstraction for testing Lyra audio forwarding without a live daemon.
pub trait AudioSink: Send {
    fn write_s16_frames(&mut self, samples: &[i16]) -> Result<usize, BridgeError>;
}

/// Dropping/silencing sink used when audio capability is denied or unavailable.
#[derive(Debug, Default)]
pub struct SilenceSink {
    pub dropped_frames: u64,
}

impl AudioSink for SilenceSink {
    fn write_s16_frames(&mut self, samples: &[i16]) -> Result<usize, BridgeError> {
        let frames = samples.len() / 2;
        self.dropped_frames = self.dropped_frames.saturating_add(frames as u64);
        Ok(frames)
    }
}

/// Live Lyra client sink talking to `choragusd` / `lyrad` via `lyra-protocol`.
pub struct LyraAudioSink {
    client: LyraClient,
    stream: LyraStream,
    started: bool,
}

impl LyraAudioSink {
    pub fn connect(sock: &Path, label: &str) -> Result<Self, BridgeError> {
        let sock_str = sock
            .to_str()
            .ok_or(BridgeError::Invalid("non-UTF8 Lyra socket path"))?;
        let mut client = LyraClient::connect(sock_str, None)?;
        let stream = client.open(StreamParams {
            role: Role::Media,
            rate: VAUD_RATE,
            channels: VAUD_CHANNELS as u8,
            buffer_ms: 100,
            label: label.to_owned(),
        })?;
        Ok(Self {
            client,
            stream,
            started: false,
        })
    }
}

impl AudioSink for LyraAudioSink {
    fn write_s16_frames(&mut self, samples: &[i16]) -> Result<usize, BridgeError> {
        let written = self.stream.write_i16(samples) as usize;
        if !self.started && written > 0 {
            let _ = self.client.start(&self.stream);
            self.started = true;
        }
        Ok(written)
    }
}

/// Resolve the target Lyra socket path (`$LYRA_SOCKET` or `/atrium/sockets/audio/audio.sock`).
pub fn default_lyra_socket() -> PathBuf {
    std::env::var_os(LYRA_SOCKET_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(JAILED_LYRA_SOCKET))
}

/// Forward a `VAUD` v1 audio stream from `guest_stream` to `sink` (or drop/silence if
/// `granted == false`). Returns the number of stereo frames processed.
pub fn pump_vaud_stream(
    mut guest_stream: UnixStream,
    granted: bool,
    sink: &mut dyn AudioSink,
) -> Result<u64, BridgeError> {
    let mut started = false;
    let mut total_frames = 0u64;
    let mut silence = SilenceSink::default();

    while let Some(rec) = read_vaud_record(&mut guest_stream, &mut started)? {
        if let VaudRecord::Data(bytes) = rec {
            let samples: Vec<i16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| i16::from_le_bytes(*c))
                .collect();
            let frames = (samples.len() / 2) as u64;
            if granted {
                sink.write_s16_frames(&samples)?;
            } else {
                silence.write_s16_frames(&samples)?;
            }
            total_frames = total_frames.saturating_add(frames);
        }
    }
    Ok(total_frames)
}

/// Open `$VAAHANA_AUDIO_SOCK` if configured and forward audio according to `granted`.
pub fn open_lyra_sink_if_granted(granted: bool, lyra_sock: &Path, label: &str) -> Box<dyn AudioSink> {
    if !granted {
        return Box::new(SilenceSink::default());
    }
    match LyraAudioSink::connect(lyra_sock, label) {
        Ok(sink) => Box::new(sink),
        Err(e) => {
            log::warn!("peregrinus-bridge: Lyra socket {} unavailable ({e}); dropping audio", lyra_sock.display());
            Box::new(SilenceSink::default())
        }
    }
}
