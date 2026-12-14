//! Initiator side of one AVDTP signalling session and its A2DP/SBC media stream.
//! The channel owner must close both channels on any error or link loss.
#![forbid(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]
#[allow(warnings, clippy::all)]
mod avdtp {
    include!(concat!(env!("OUT_DIR"), "/avdtp.rs"));
}
pub mod avrcp;

use nanoaudio_core::codec::Encoder;
use nanoaudio_sbc::{SbcChannelMode, SbcEncoder, SbcParameters};
use pdl_runtime::Packet;
use rand_core::{OsRng, RngCore};
use std::io::{self, ErrorKind};

/// Vinculum's basic-mode L2CAP SDU limit.
pub const MAX_SDU: usize = 672;
/// Strict upper bound on peer-reported AVDTP delay: 10,000 tenths of a ms (1.0 s),
/// matching Lyra's `MAX_DEVICE_DELAY_S`.
pub const MAX_DELAY_TENTHS_MS: u16 = 10_000;

const DISCOVER: u8 = 0x01;
const GET_CAPABILITIES: u8 = 0x02;
const SET_CONFIGURATION: u8 = 0x03;
const OPEN: u8 = 0x06;
const START: u8 = 0x07;
const CLOSE: u8 = 0x08;
const ABORT: u8 = 0x0A;
const GET_ALL_CAPABILITIES: u8 = 0x0C;
const DELAYREPORT: u8 = 0x0D;

const MSG_COMMAND: u8 = 0;
const MSG_GENERAL_REJECT: u8 = 1;
const MSG_RESPONSE_ACCEPT: u8 = 2;
const MSG_RESPONSE_REJECT: u8 = 3;

const ERR_BAD_LENGTH: u8 = 0x11;
const ERR_BAD_ACP_SEID: u8 = 0x12;
const ERR_BAD_PAYLOAD_FORMAT: u8 = 0x18;
const ERR_NOT_SUPPORTED_COMMAND: u8 = 0x29;
const ERR_BAD_STATE: u8 = 0x31;

const CAT_MEDIA_TRANSPORT: u8 = 0x01;
const CAT_MEDIA_CODEC: u8 = 0x07;
const CAT_DELAY_REPORTING: u8 = 0x08;

const SBC_BLOCKS_BANDS_LOUDNESS: u8 = 0x15;
const HEADER: usize = 13; // RTP plus the SBC payload header.
const LOCAL_SEID_NUM: u8 = 1;
const LOCAL_SEID: u8 = LOCAL_SEID_NUM << 2;
const FRAMES_PER_SBC: usize = 128; // 16 blocks of 8 subbands.
const MAX_SBC_PER_PACKET: usize = 5;
const MAX_INTERLEAVED_COMMANDS: usize = 8;
const MAX_POLL_PACKETS: usize = 8;
const MAX_BAD_COMMANDS: u8 = 8;

/// Convert an AVDTP delay value (in tenths of a millisecond, bounded to
/// `MAX_DELAY_TENTHS_MS`) to sample frames at `rate` Hz, rounded to the nearest
/// frame.
pub fn delay_tenths_ms_to_frames(tenths_ms: u16, rate: u32) -> u32 {
    let clamped = tenths_ms.min(MAX_DELAY_TENTHS_MS);
    ((u64::from(clamped) * u64::from(rate) + 5_000) / 10_000) as u32
}

/// Already-authorized AVDTP channels on a single Classic link. Signalling
/// reads have a deadline, return one complete SDU and reject oversized SDUs.
pub trait Channels {
    /// Send one complete AVDTP signalling SDU.
    fn send_signal(&mut self, packet: &[u8]) -> io::Result<()>;
    /// Wait (with deadline) for the next complete AVDTP signalling SDU.
    fn recv_signal(&mut self, reply: &mut [u8; MAX_SDU]) -> io::Result<usize>;
    /// Non-blocking poll for an unsolicited AVDTP signalling SDU (such as
    /// `AVDTP_DELAYREPORT`).
    fn try_recv_signal(&mut self, _buf: &mut [u8; MAX_SDU]) -> io::Result<Option<usize>> {
        Ok(None)
    }
    /// Open the second channel on the same PSM and return its peer MTU.
    fn open_media(&mut self) -> io::Result<u16>;
    fn send_media(&mut self, packet: &[u8]) -> io::Result<()>;
    fn close_media(&mut self) -> io::Result<()>;
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, reason)
}

struct Reply {
    message_type: u8,
    body: Vec<u8>,
}

struct Signalling {
    label: u8,
    delay_reporting: bool,
    delay_tenths_ms: Option<u16>,
    bad_commands: u8,
}

impl Signalling {
    fn new() -> Self {
        Self {
            label: 0,
            delay_reporting: false,
            delay_tenths_ms: None,
            bad_commands: 0,
        }
    }

    fn note_bad_command(&mut self) -> io::Result<()> {
        self.bad_commands = self.bad_commands.saturating_add(1);
        if self.bad_commands >= MAX_BAD_COMMANDS {
            return Err(invalid("too many invalid AVDTP commands"));
        }
        Ok(())
    }

    fn send_response(
        &self,
        channels: &mut impl Channels,
        label: u8,
        message_type: u8,
        signal: u8,
        error: Option<u8>,
    ) -> io::Result<()> {
        let header = (label << 4) | (message_type & 0x03);
        match error {
            Some(code) => channels.send_signal(&[header, signal, code]),
            None => channels.send_signal(&[header, signal]),
        }
    }

    /// Validate and answer one peer-initiated AVDTP signalling command.
    fn handle_incoming_command(
        &mut self,
        channels: &mut impl Channels,
        sig: avdtp::Signal,
    ) -> io::Result<()> {
        match sig.signal_id {
            DELAYREPORT => {
                if !self.delay_reporting {
                    self.send_response(
                        channels,
                        sig.label,
                        MSG_RESPONSE_REJECT,
                        DELAYREPORT,
                        Some(ERR_BAD_STATE),
                    )?;
                    return self.note_bad_command();
                }
                let Ok(report) = avdtp::DelayReport::decode_full(&sig.body) else {
                    self.send_response(
                        channels,
                        sig.label,
                        MSG_RESPONSE_REJECT,
                        DELAYREPORT,
                        Some(ERR_BAD_LENGTH),
                    )?;
                    return self.note_bad_command();
                };
                if report.acp_seid != LOCAL_SEID_NUM {
                    self.send_response(
                        channels,
                        sig.label,
                        MSG_RESPONSE_REJECT,
                        DELAYREPORT,
                        Some(ERR_BAD_ACP_SEID),
                    )?;
                    return self.note_bad_command();
                }
                let delay = u16::from_be_bytes([report.delay_msb, report.delay_lsb]);
                if delay > MAX_DELAY_TENTHS_MS {
                    self.send_response(
                        channels,
                        sig.label,
                        MSG_RESPONSE_REJECT,
                        DELAYREPORT,
                        Some(ERR_BAD_PAYLOAD_FORMAT),
                    )?;
                    return self.note_bad_command();
                }
                self.delay_tenths_ms = Some(delay);
                self.send_response(
                    channels,
                    sig.label,
                    MSG_RESPONSE_ACCEPT,
                    DELAYREPORT,
                    None,
                )
            }
            CLOSE | ABORT => {
                let &[seid_byte] = sig.body.as_slice() else {
                    self.send_response(
                        channels,
                        sig.label,
                        MSG_RESPONSE_REJECT,
                        sig.signal_id,
                        Some(ERR_BAD_LENGTH),
                    )?;
                    return self.note_bad_command();
                };
                if (seid_byte >> 2) != LOCAL_SEID_NUM {
                    self.send_response(
                        channels,
                        sig.label,
                        MSG_RESPONSE_REJECT,
                        sig.signal_id,
                        Some(ERR_BAD_ACP_SEID),
                    )?;
                    return self.note_bad_command();
                }
                self.send_response(
                    channels,
                    sig.label,
                    MSG_RESPONSE_ACCEPT,
                    sig.signal_id,
                    None,
                )?;
                Err(io::Error::new(
                    ErrorKind::ConnectionReset,
                    "peer closed AVDTP stream",
                ))
            }
            DISCOVER..=GET_ALL_CAPABILITIES => {
                self.send_response(
                    channels,
                    sig.label,
                    MSG_RESPONSE_REJECT,
                    sig.signal_id,
                    Some(ERR_NOT_SUPPORTED_COMMAND),
                )?;
                self.note_bad_command()
            }
            _ => {
                self.send_response(
                    channels,
                    sig.label,
                    MSG_GENERAL_REJECT,
                    sig.signal_id,
                    None,
                )?;
                self.note_bad_command()
            }
        }
    }

    fn request(
        &mut self,
        channels: &mut impl Channels,
        signal: u8,
        payload: &[u8],
    ) -> io::Result<Reply> {
        let mut reply = [0; MAX_SDU];
        let label = self.label;
        self.label = (self.label + 1) & 15;
        let mut packet = vec![label << 4, signal];
        packet.extend_from_slice(payload);
        channels.send_signal(&packet)?;

        for _ in 0..=MAX_INTERLEAVED_COMMANDS {
            let len = channels.recv_signal(&mut reply)?;
            let bytes = reply
                .get(..len)
                .ok_or_else(|| invalid("oversized AVDTP reply"))?;
            let result =
                avdtp::Signal::decode_full(bytes).map_err(|_| invalid("malformed AVDTP reply"))?;
            if result.packet_type != 0 {
                return Err(invalid("fragmented AVDTP signalling packet"));
            }
            if result.message_type == MSG_COMMAND {
                self.handle_incoming_command(channels, result)?;
                continue;
            }
            if result.label != label || result.signal_id != signal {
                return Err(invalid("unexpected AVDTP response label or signal ID"));
            }
            return Ok(Reply {
                message_type: result.message_type,
                body: result.body,
            });
        }
        Err(invalid("too many interleaved AVDTP commands before reply"))
    }

    fn command(
        &mut self,
        channels: &mut impl Channels,
        signal: u8,
        payload: &[u8],
    ) -> io::Result<Vec<u8>> {
        let reply = self.request(channels, signal, payload)?;
        if reply.message_type != MSG_RESPONSE_ACCEPT {
            return Err(invalid("rejected AVDTP response"));
        }
        Ok(reply.body)
    }

    fn accept(
        &mut self,
        channels: &mut impl Channels,
        signal: u8,
        payload: &[u8],
    ) -> io::Result<()> {
        if self.command(channels, signal, payload)?.is_empty() {
            Ok(())
        } else {
            Err(invalid("unexpected payload in AVDTP acceptance"))
        }
    }

    fn poll(&mut self, channels: &mut impl Channels) -> io::Result<Option<u16>> {
        let mut buf = [0; MAX_SDU];
        let before = self.delay_tenths_ms;
        for _ in 0..MAX_POLL_PACKETS {
            let Some(len) = channels.try_recv_signal(&mut buf)? else {
                break;
            };
            let bytes = buf
                .get(..len)
                .ok_or_else(|| invalid("oversized AVDTP signalling SDU"))?;
            let sig = avdtp::Signal::decode_full(bytes)
                .map_err(|_| invalid("malformed AVDTP signalling packet"))?;
            if sig.packet_type != 0 || sig.message_type != MSG_COMMAND {
                return Err(invalid("unexpected or fragmented AVDTP signalling packet"));
            }
            self.handle_incoming_command(channels, sig)?;
        }
        if self.delay_tenths_ms != before {
            Ok(self.delay_tenths_ms)
        } else {
            Ok(None)
        }
    }
}

#[derive(Clone, Copy)]
struct Config {
    frequency_mode: u8,
    parameters: SbcParameters,
    delay_reporting: bool,
}

impl Config {
    fn from_capabilities(data: &[u8]) -> io::Result<Option<Self>> {
        let capabilities = avdtp::Capabilities::decode_full(data)
            .map_err(|_| invalid("malformed AVDTP capabilities"))?;
        let mut transport = false;
        let mut codec = None;
        let mut delay_reporting = false;
        for cap in capabilities.list {
            match cap.category {
                CAT_MEDIA_TRANSPORT if transport || !cap.value.is_empty() => {
                    return Err(invalid("invalid media transport capability"))
                }
                CAT_MEDIA_TRANSPORT => transport = true,
                CAT_MEDIA_CODEC if codec.is_some() => {
                    return Err(invalid("duplicate media codec capability"))
                }
                CAT_MEDIA_CODEC => codec = Some(cap.value),
                CAT_DELAY_REPORTING if delay_reporting || !cap.value.is_empty() => {
                    return Err(invalid("invalid delay reporting capability"))
                }
                CAT_DELAY_REPORTING => delay_reporting = true,
                _ => {}
            }
        }
        let Some(codec) = codec else { return Ok(None) };
        let Ok(avdtp::SbcCodec {
            media_type: 0,
            codec_type: 0,
            modes,
            blocks,
            minimum: min,
            maximum: max,
        }) = avdtp::SbcCodec::decode_full(&codec)
        else {
            return Ok(None);
        };
        // Audio SBC, 16 blocks, 8 subbands, loudness allocation.
        if !transport
            || blocks & SBC_BLOCKS_BANDS_LOUDNESS != SBC_BLOCKS_BANDS_LOUDNESS
            || min < 2
            || min > max
            || max > 250
        {
            return Ok(None);
        }
        let (frequency, rate, target) = if modes & 0x10 != 0 {
            (0x10, 48_000, 51)
        } else if modes & 0x20 != 0 {
            (0x20, 44_100, 53)
        } else {
            return Ok(None);
        };
        let (mode, channel_mode) = if modes & 1 != 0 {
            (1, SbcChannelMode::JointStereo)
        } else if modes & 2 != 0 {
            (2, SbcChannelMode::Stereo)
        } else {
            return Ok(None);
        };
        let bitpool = target.min(max);
        if bitpool < min {
            return Ok(None);
        }
        Ok(Some(Self {
            frequency_mode: frequency | mode,
            parameters: SbcParameters {
                sample_rate: rate,
                channel_mode,
                bitpool,
                ..SbcParameters::HIGH_QUALITY
            },
            delay_reporting,
        }))
    }
}

/// A started stream. The encoder keeps its analysis filter across packets.
pub struct Stream<C> {
    channels: C,
    signalling: Signalling,
    seid: u8,
    encoder: SbcEncoder,
    sbc_frames: u8,
    sequence: u16,
    timestamp: u32,
    ssrc: u32,
}

impl<C: Channels> Stream<C> {
    pub fn start(mut channels: C) -> io::Result<Self> {
        let mut signalling = Signalling::new();
        let discovery = signalling.command(&mut channels, DISCOVER, &[])?;
        if discovery.len() > 62 * 2 {
            return Err(invalid("oversized AVDTP endpoint list"));
        }
        let endpoints = avdtp::Discovery::decode_full(&discovery)
            .map_err(|_| invalid("malformed AVDTP endpoint list"))?;
        for endpoint in endpoints.endpoints {
            if !(1..=62).contains(&endpoint.seid)
                || endpoint.in_use != 0
                || endpoint.sink != 1
                || endpoint.media_type != 0
            {
                continue;
            }
            let seid = endpoint.seid << 2;
            // AVDTP 1.3 exposes Delay Reporting via GET_ALL_CAPABILITIES (0x0C).
            // Fall back to GET_CAPABILITIES (0x02) on an AVDTP 1.2 General/Response Reject.
            let capabilities = match signalling.request(&mut channels, GET_ALL_CAPABILITIES, &[seid])?
            {
                Reply {
                    message_type: MSG_RESPONSE_ACCEPT,
                    body,
                } => body,
                Reply {
                    message_type: MSG_GENERAL_REJECT,
                    body,
                } if body.is_empty() => {
                    signalling.command(&mut channels, GET_CAPABILITIES, &[seid])?
                }
                Reply {
                    message_type: MSG_RESPONSE_REJECT,
                    body,
                } if body.len() == 1 => {
                    signalling.command(&mut channels, GET_CAPABILITIES, &[seid])?
                }
                _ => return Err(invalid("unexpected AVDTP capabilities reply")),
            };
            let Some(config) = Config::from_capabilities(&capabilities)? else {
                continue;
            };
            let pool = config.parameters.bitpool;
            let mut cfg = vec![
                seid,
                LOCAL_SEID,
                CAT_MEDIA_TRANSPORT,
                0,
                CAT_MEDIA_CODEC,
                6,
                0,
                0,
                config.frequency_mode,
                SBC_BLOCKS_BANDS_LOUDNESS,
                pool,
                pool,
            ];
            if config.delay_reporting {
                cfg.extend_from_slice(&[CAT_DELAY_REPORTING, 0]);
            }
            signalling.accept(&mut channels, SET_CONFIGURATION, &cfg)?;
            // Per AVDTP 1.3 §6.13, the sink may send its initial DELAYREPORT
            // right after SET_CONFIGURATION (before OPEN or START).
            signalling.delay_reporting = config.delay_reporting;
            signalling.accept(&mut channels, OPEN, &[seid])?;
            let mtu = usize::from(channels.open_media()?).min(MAX_SDU);
            let count = (mtu.saturating_sub(HEADER) / config.parameters.frame_length())
                .min(MAX_SBC_PER_PACKET);
            if count == 0 {
                return Err(invalid("media MTU cannot hold one SBC frame"));
            }
            let encoder = SbcEncoder::new(config.parameters)
                .map_err(|_| invalid("invalid SBC configuration"))?;
            let mut seed = [0; 10];
            OsRng
                .try_fill_bytes(&mut seed)
                .map_err(|err| io::Error::other(err.to_string()))?;
            signalling.accept(&mut channels, START, &[seid])?;
            let [a, b, c, d, e, f, g, h, i, j] = seed;
            let mut stream = Self {
                channels,
                signalling,
                seid,
                encoder,
                sbc_frames: u8::try_from(count).map_err(|_| invalid("SBC count"))?,
                sequence: u16::from_be_bytes([a, b]),
                timestamp: u32::from_be_bytes([c, d, e, f]),
                ssrc: u32::from_be_bytes([g, h, i, j]),
            };
            // Drain any initial AVDTP_DELAYREPORT already queued on the link.
            stream.poll_signalling()?;
            return Ok(stream);
        }
        Err(io::Error::new(
            ErrorKind::Unsupported,
            "no available stereo SBC sink",
        ))
    }

    pub fn rate(&self) -> u32 {
        self.encoder.parameters().sample_rate
    }
    pub fn pcm_frames(&self) -> usize {
        usize::from(self.sbc_frames) * FRAMES_PER_SBC
    }
    /// Whether AVDTP Delay Reporting (category 0x08) was negotiated for this stream.
    pub fn delay_reporting(&self) -> bool {
        self.signalling.delay_reporting
    }
    /// Latest validated sink delay report in tenths of a millisecond, if received.
    pub fn delay_tenths_ms(&self) -> Option<u16> {
        self.signalling.delay_tenths_ms
    }
    /// Latest validated sink delay report converted to negotiated-rate sample frames
    /// (0 if no report has been received yet).
    pub fn reported_delay_frames(&self) -> u32 {
        self.signalling
            .delay_tenths_ms
            .map_or(0, |d| delay_tenths_ms_to_frames(d, self.rate()))
    }
    /// Process pending incoming AVDTP signalling commands (such as `AVDTP_DELAYREPORT`)
    /// without blocking. Returns `Ok(Some(new_delay_tenths_ms))` if the reported
    /// delay changed.
    pub fn poll_signalling(&mut self) -> io::Result<Option<u16>> {
        self.signalling.poll(&mut self.channels)
    }
    pub fn channels_mut(&mut self) -> &mut C {
        &mut self.channels
    }

    pub fn send(&mut self, stereo_pcm: &[f32]) -> io::Result<()> {
        if stereo_pcm.len() != self.pcm_frames() * 2 {
            return Err(invalid("incorrect stereo PCM packet length"));
        }
        let mut packet = [0; MAX_SDU];
        packet[0..2].copy_from_slice(&[0x80, 96]);
        packet[2..4].copy_from_slice(&self.sequence.to_be_bytes());
        packet[4..8].copy_from_slice(&self.timestamp.to_be_bytes());
        packet[8..12].copy_from_slice(&self.ssrc.to_be_bytes());
        packet[12] = self.sbc_frames;
        let mut end = HEADER;
        for frame in stereo_pcm.chunks_exact(FRAMES_PER_SBC * 2) {
            let mut samples = [0i16; FRAMES_PER_SBC * 2];
            for (dst, src) in samples.iter_mut().zip(frame) {
                *dst = (src * 32768.0).round() as i16;
            }
            let progress = self
                .encoder
                .encode(&samples, &mut packet[end..])
                .map_err(|_| invalid("SBC encoding failed"))?;
            end += progress.produced;
        }
        self.channels.send_media(&packet[..end])?;
        self.sequence = self.sequence.wrapping_add(1);
        self.timestamp = self
            .timestamp
            .wrapping_add(u32::from(self.sbc_frames) * 128);
        Ok(())
    }

    pub fn close(mut self) -> io::Result<()> {
        self.signalling
            .accept(&mut self.channels, CLOSE, &[self.seid])?;
        self.channels.close_media()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct Peer {
        offers: Vec<u8>,
        responses: Vec<Vec<u8>>,
        commands: Vec<Vec<u8>>,
        inbox: VecDeque<Vec<u8>>,
        interleave_on_open: Vec<Vec<u8>>,
        reject_get_all_caps: Option<u8>, // None = accept 0x0C, Some(1) = general reject, Some(3) = response reject
        mtu: u16,
        media: Vec<Vec<u8>>,
    }

    impl Peer {
        fn stereo() -> Self {
            Self {
                offers: vec![4, 8],
                responses: vec![vec![1, 0, 7, 6, 0, 0, 0x22, 0x15, 2, 35]],
                commands: Vec::new(),
                inbox: VecDeque::new(),
                interleave_on_open: Vec::new(),
                reject_get_all_caps: None,
                mtu: 200,
                media: Vec::new(),
            }
        }

        fn stereo_with_delay_reporting() -> Self {
            let mut p = Self::stereo();
            p.responses = vec![vec![1, 0, 7, 6, 0, 0, 0x11, 0x15, 2, 51, 8, 0]];
            p.mtu = 672;
            p
        }
    }

    fn delay_report_cmd(label: u8, acp_seid: u8, delay_tenths_ms: u16) -> Vec<u8> {
        let [msb, lsb] = delay_tenths_ms.to_be_bytes();
        vec![label << 4, DELAYREPORT, acp_seid << 2, msb, lsb]
    }

    impl Channels for &mut Peer {
        fn send_signal(&mut self, cmd: &[u8]) -> io::Result<()> {
            self.commands.push(cmd.to_vec());
            // Peer only generates replies to commands (message_type == 0).
            if cmd[0] & 0x03 != MSG_COMMAND {
                return Ok(());
            }
            if cmd[1] == GET_ALL_CAPABILITIES {
                if let Some(kind) = self.reject_get_all_caps {
                    let mut reply = vec![(cmd[0] & 0xF0) | kind, cmd[1]];
                    if kind == MSG_RESPONSE_REJECT {
                        reply.push(ERR_NOT_SUPPORTED_COMMAND);
                    }
                    self.inbox.push_back(reply);
                    return Ok(());
                }
            }
            if cmd[1] == OPEN {
                for pkt in self.interleave_on_open.drain(..) {
                    self.inbox.push_back(pkt);
                }
            }
            let mut reply = vec![cmd[0] | MSG_RESPONSE_ACCEPT, cmd[1]];
            match cmd[1] {
                DISCOVER => reply.extend_from_slice(&self.offers),
                GET_ALL_CAPABILITIES | GET_CAPABILITIES => {
                    reply.extend_from_slice(&self.responses.remove(0))
                }
                _ => {}
            }
            self.inbox.push_back(reply);
            Ok(())
        }
        fn recv_signal(&mut self, reply: &mut [u8; MAX_SDU]) -> io::Result<usize> {
            let next = self
                .inbox
                .pop_front()
                .ok_or_else(|| io::Error::new(ErrorKind::UnexpectedEof, "no reply"))?;
            reply[..next.len()].copy_from_slice(&next);
            Ok(next.len())
        }
        fn try_recv_signal(&mut self, buf: &mut [u8; MAX_SDU]) -> io::Result<Option<usize>> {
            let Some(next) = self.inbox.pop_front() else {
                return Ok(None);
            };
            buf[..next.len()].copy_from_slice(&next);
            Ok(Some(next.len()))
        }
        fn open_media(&mut self) -> io::Result<u16> {
            Ok(self.mtu)
        }
        fn close_media(&mut self) -> io::Result<()> {
            Ok(())
        }
        fn send_media(&mut self, packet: &[u8]) -> io::Result<()> {
            self.media.push(packet.to_vec());
            Ok(())
        }
    }

    #[test]
    fn selects_available_sink_and_fits_lower_rate_and_pool_to_media_mtu() {
        let mut peer = Peer::stereo();
        // A source, an in-use sink, a sink without SBC and a 44.1 kHz sink.
        peer.offers = vec![4, 0, 10, 8, 12, 8, 16, 8];
        peer.responses.insert(0, vec![1, 0, 7, 2, 0, 2]);
        let mut stream = Stream::start(&mut peer).unwrap();
        assert_eq!(stream.rate(), 44_100);
        assert!(!stream.delay_reporting());
        assert_eq!(
            stream.channels.commands[3],
            [0x30, 3, 16, 4, 1, 0, 7, 6, 0, 0, 0x22, 0x15, 35, 35]
        );
        assert_eq!(stream.pcm_frames(), 256);
        stream.sequence = u16::MAX;
        stream.timestamp = u32::MAX - 127;
        assert!(stream.send(&[0.0; 2]).is_err());
        for _ in 0..2 {
            stream.send(&[0.0; 512]).unwrap();
        }
        assert_eq!(stream.channels.media.len(), 2);
        assert!(stream
            .channels
            .media
            .iter()
            .all(|p| p.len() <= 200 && p[12] == 2));
        assert_eq!(&stream.channels.media[1][2..8], &[0, 0, 0, 0, 0, 128]);
        stream.close().unwrap();
        assert_eq!(peer.commands.last().unwrap()[1..], [8, 16]);
    }

    #[test]
    fn negotiates_delay_reporting_and_handles_initial_and_dynamic_delay_reports() {
        let mut peer = Peer::stereo_with_delay_reporting();
        // Initial delay report of 150.0 ms (1500 tenths of ms) arrives interleaved before OPEN reply.
        peer.interleave_on_open
            .push(delay_report_cmd(7, LOCAL_SEID_NUM, 1500));

        let mut stream = Stream::start(&mut peer).unwrap();
        assert!(stream.delay_reporting());
        assert_eq!(stream.rate(), 48_000);
        assert_eq!(stream.delay_tenths_ms(), Some(1500));
        assert_eq!(stream.reported_delay_frames(), 7200);

        // SET_CONFIGURATION must include Delay Reporting capability [0x08, 0x00].
        assert_eq!(
            stream.channels.commands[2],
            [0x20, SET_CONFIGURATION, 4, 4, 1, 0, 7, 6, 0, 0, 0x11, 0x15, 51, 51, 8, 0]
        );
        // The source must have sent AVDTP_DELAYREPORT Response Accept for transaction label 7.
        assert!(stream
            .channels
            .commands
            .contains(&vec![(7 << 4) | MSG_RESPONSE_ACCEPT, DELAYREPORT]));

        // Dynamic update mid-stream: 235.5 ms (2355 tenths of ms -> 11304 frames at 48 kHz).
        stream
            .channels
            .inbox
            .push_back(delay_report_cmd(11, LOCAL_SEID_NUM, 2355));
        assert_eq!(stream.poll_signalling().unwrap(), Some(2355));
        assert_eq!(stream.delay_tenths_ms(), Some(2355));
        assert_eq!(stream.reported_delay_frames(), 11_304);
        assert_eq!(
            stream.channels.commands.last().unwrap(),
            &vec![(11 << 4) | MSG_RESPONSE_ACCEPT, DELAYREPORT]
        );

        // Boundary values: 0 and MAX_DELAY_TENTHS_MS (10,000 = 1.0 s) are accepted.
        stream
            .channels
            .inbox
            .push_back(delay_report_cmd(12, LOCAL_SEID_NUM, 0));
        assert_eq!(stream.poll_signalling().unwrap(), Some(0));
        assert_eq!(stream.reported_delay_frames(), 0);

        stream
            .channels
            .inbox
            .push_back(delay_report_cmd(13, LOCAL_SEID_NUM, MAX_DELAY_TENTHS_MS));
        assert_eq!(stream.poll_signalling().unwrap(), Some(MAX_DELAY_TENTHS_MS));
        assert_eq!(stream.reported_delay_frames(), 48_000);
    }

    #[test]
    fn falls_back_to_get_capabilities_on_avdtp_1_2_reject() {
        for kind in [MSG_GENERAL_REJECT, MSG_RESPONSE_REJECT] {
            let mut peer = Peer::stereo();
            peer.reject_get_all_caps = Some(kind);
            let stream = Stream::start(&mut peer).unwrap();
            assert!(!stream.delay_reporting());
            assert_eq!(stream.channels.commands[1][1], GET_ALL_CAPABILITIES);
            assert_eq!(stream.channels.commands[2][1], GET_CAPABILITIES);
            // SET_CONFIGURATION does not advertise [8, 0].
            assert!(!stream.channels.commands[3].ends_with(&[CAT_DELAY_REPORTING, 0]));
        }
    }

    #[test]
    fn rejects_invalid_out_of_bounds_and_unnegotiated_delay_reports() {
        // 1. Negotiated stream rejects out-of-bounds delay, wrong SEID, and bad length
        //    without mutating the last good delay.
        let mut peer = Peer::stereo_with_delay_reporting();
        let mut stream = Stream::start(&mut peer).unwrap();
        stream
            .channels
            .inbox
            .push_back(delay_report_cmd(1, LOCAL_SEID_NUM, 1200));
        assert_eq!(stream.poll_signalling().unwrap(), Some(1200));

        // Over MAX_DELAY_TENTHS_MS (10,001 -> ERR_BAD_PAYLOAD_FORMAT).
        stream
            .channels
            .inbox
            .push_back(delay_report_cmd(2, LOCAL_SEID_NUM, MAX_DELAY_TENTHS_MS + 1));
        assert_eq!(stream.poll_signalling().unwrap(), None);
        assert_eq!(stream.delay_tenths_ms(), Some(1200));
        assert_eq!(
            stream.channels.commands.last().unwrap(),
            &vec![(2 << 4) | MSG_RESPONSE_REJECT, DELAYREPORT, ERR_BAD_PAYLOAD_FORMAT]
        );

        // Wrong ACP SEID (2 instead of 1 -> ERR_BAD_ACP_SEID).
        stream
            .channels
            .inbox
            .push_back(delay_report_cmd(3, 2, 1500));
        assert_eq!(stream.poll_signalling().unwrap(), None);
        assert_eq!(stream.delay_tenths_ms(), Some(1200));
        assert_eq!(
            stream.channels.commands.last().unwrap(),
            &vec![(3 << 4) | MSG_RESPONSE_REJECT, DELAYREPORT, ERR_BAD_ACP_SEID]
        );

        // Truncated or extra bytes -> ERR_BAD_LENGTH.
        stream
            .channels
            .inbox
            .push_back(vec![4 << 4, DELAYREPORT, LOCAL_SEID, 0x05]);
        assert_eq!(stream.poll_signalling().unwrap(), None);
        assert_eq!(
            stream.channels.commands.last().unwrap(),
            &vec![(4 << 4) | MSG_RESPONSE_REJECT, DELAYREPORT, ERR_BAD_LENGTH]
        );

        stream
            .channels
            .inbox
            .push_back(vec![5 << 4, DELAYREPORT, LOCAL_SEID, 0x05, 0xDC, 0x00]);
        assert_eq!(stream.poll_signalling().unwrap(), None);
        assert_eq!(
            stream.channels.commands.last().unwrap(),
            &vec![(5 << 4) | MSG_RESPONSE_REJECT, DELAYREPORT, ERR_BAD_LENGTH]
        );

        // 2. Unnegotiated stream rejects DELAYREPORT with ERR_BAD_STATE.
        let mut peer2 = Peer::stereo();
        let mut stream2 = Stream::start(&mut peer2).unwrap();
        assert!(!stream2.delay_reporting());
        stream2
            .channels
            .inbox
            .push_back(delay_report_cmd(6, LOCAL_SEID_NUM, 1000));
        assert_eq!(stream2.poll_signalling().unwrap(), None);
        assert_eq!(stream2.delay_tenths_ms(), None);
        assert_eq!(
            stream2.channels.commands.last().unwrap(),
            &vec![(6 << 4) | MSG_RESPONSE_REJECT, DELAYREPORT, ERR_BAD_STATE]
        );
    }

    #[test]
    fn bounds_interleaved_commands_and_repeated_bad_commands() {
        // Interleaved flood before OPEN reply drops the peer.
        let mut peer = Peer::stereo_with_delay_reporting();
        for i in 0..=MAX_INTERLEAVED_COMMANDS {
            peer.interleave_on_open
                .push(delay_report_cmd((i as u8) & 15, LOCAL_SEID_NUM, 1000));
        }
        assert!(Stream::start(&mut peer).is_err());

        // Repeated invalid delay reports hit MAX_BAD_COMMANDS and drop the peer.
        let mut peer = Peer::stereo_with_delay_reporting();
        let mut stream = Stream::start(&mut peer).unwrap();
        for i in 0..MAX_BAD_COMMANDS {
            stream
                .channels
                .inbox
                .push_back(delay_report_cmd(i & 15, LOCAL_SEID_NUM, u16::MAX));
        }
        assert!(stream.poll_signalling().is_err());
    }

    #[test]
    fn fails_before_start_on_malformed_incompatible_or_oversized_offers() {
        for caps in [
            vec![1, 0, 7],
            vec![1, 0, 7, 6, 0],                        // truncated
            vec![7, 6, 0, 0, 0x11, 0x15, 2, 51],        // no transport
            vec![1, 0, 7, 6, 0, 0, 0x11, 0x15, 52, 51], // backwards range
            vec![1, 0, 7, 6, 0, 0, 0x11, 0x11, 2, 51],  // no 8-subband mode
            vec![1, 0, 7, 6, 0, 0, 0x11, 0x15, 2, 51, 8, 1, 0], // non-empty delay reporting
            vec![1, 0, 7, 6, 0, 0, 0x11, 0x15, 2, 51, 8, 0, 8, 0], // duplicate delay reporting
        ] {
            let mut peer = Peer::stereo();
            peer.responses = vec![caps];
            assert!(Stream::start(&mut peer).is_err());
            assert_eq!(peer.commands.len(), 2);
        }
        let mut peer = Peer::stereo();
        peer.offers = vec![4; 126];
        assert!(Stream::start(&mut peer).is_err());
        assert_eq!(peer.commands.len(), 1);
        let mut peer = Peer::stereo();
        peer.mtu = 48;
        assert!(Stream::start(&mut peer).is_err());
        assert_eq!(peer.commands.last().unwrap()[1], 6);
    }

    #[test]
    fn refuses_wrong_transaction_rejection_and_fragmentation() {
        struct Response([u8; 2]);
        impl Channels for Response {
            fn send_signal(&mut self, _: &[u8]) -> io::Result<()> {
                Ok(())
            }
            fn recv_signal(&mut self, out: &mut [u8; MAX_SDU]) -> io::Result<usize> {
                out[..2].copy_from_slice(&self.0);
                Ok(2)
            }
            fn open_media(&mut self) -> io::Result<u16> {
                unreachable!()
            }
            fn close_media(&mut self) -> io::Result<()> {
                Ok(())
            }
            fn send_media(&mut self, _: &[u8]) -> io::Result<()> {
                unreachable!()
            }
        }
        for reply in [[0x12, 1], [3, 1], [6, 1], [2, 2]] {
            let mut signalling = Signalling::new();
            assert!(signalling.accept(&mut Response(reply), 1, &[]).is_err());
        }
    }

    #[test]
    fn delay_conversion_rounds_accurately_and_clamps_to_bound() {
        assert_eq!(delay_tenths_ms_to_frames(0, 48_000), 0);
        assert_eq!(delay_tenths_ms_to_frames(1500, 48_000), 7200);
        assert_eq!(delay_tenths_ms_to_frames(1500, 44_100), 6615);
        assert_eq!(delay_tenths_ms_to_frames(1234, 48_000), 5923);
        assert_eq!(delay_tenths_ms_to_frames(MAX_DELAY_TENTHS_MS, 48_000), 48_000);
        assert_eq!(delay_tenths_ms_to_frames(u16::MAX, 48_000), 48_000);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use nanoaudio_sbc::{SbcAllocation, SBC_MAXIMUM_FRAME_LENGTH, SBC_MAXIMUM_FRAME_SAMPLES};

    struct OneShotChannel {
        sdu: [u8; 8],
        len: usize,
        sent_responses: usize,
        delivered: bool,
    }

    impl Channels for OneShotChannel {
        fn send_signal(&mut self, packet: &[u8]) -> io::Result<()> {
            assert!(packet.len() <= MAX_SDU);
            self.sent_responses += 1;
            Ok(())
        }
        fn recv_signal(&mut self, _reply: &mut [u8; MAX_SDU]) -> io::Result<usize> {
            Err(io::Error::new(ErrorKind::UnexpectedEof, "unused"))
        }
        fn try_recv_signal(&mut self, buf: &mut [u8; MAX_SDU]) -> io::Result<Option<usize>> {
            if self.delivered {
                return Ok(None);
            }
            self.delivered = true;
            if self.len <= buf.len() {
                buf[..self.len].copy_from_slice(&self.sdu[..self.len]);
            }
            Ok(Some(self.len))
        }
        fn open_media(&mut self) -> io::Result<u16> {
            Ok(MAX_SDU as u16)
        }
        fn send_media(&mut self, _packet: &[u8]) -> io::Result<()> {
            Ok(())
        }
        fn close_media(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn prove_avdtp_signal_decode_no_panic() {
        let buf: [u8; 4] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        if let Ok(sig) = avdtp::Signal::decode_full(&buf[..len]) {
            assert!(len >= 2);
            assert!(sig.message_type <= 3);
            assert!(sig.packet_type <= 3);
            assert!(sig.label <= 15);
            assert_eq!(sig.body.len(), len - 2);
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_avdtp_discovery_decode_no_panic() {
        let dbuf: [u8; 4] = kani::any();
        let dlen: usize = kani::any();
        kani::assume(dlen <= dbuf.len());
        if let Ok(disc) = avdtp::Discovery::decode_full(&dbuf[..dlen]) {
            assert_eq!(dlen % 2, 0);
            assert_eq!(disc.endpoints.len(), dlen / 2);
            for ep in &disc.endpoints {
                assert!(ep.seid <= 0x3F);
                assert!(ep.in_use <= 1);
                assert!(ep.sink <= 1);
                assert!(ep.media_type <= 0x0F);
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_avdtp_delay_report_and_signalling_bounds() {
        let delay_reporting: bool = kani::any();
        let bad_commands: u8 = kani::any();
        kani::assume(bad_commands < MAX_BAD_COMMANDS);
        let has_prev: bool = kani::any();
        let prev_delay: u16 = kani::any();
        kani::assume(prev_delay <= MAX_DELAY_TENTHS_MS);

        let mut signalling = Signalling {
            label: kani::any::<u8>() & 0x0F,
            delay_reporting,
            delay_tenths_ms: has_prev.then_some(prev_delay),
            bad_commands,
        };

        let body: [u8; 3] = kani::any();
        let sig = avdtp::Signal {
            message_type: MSG_COMMAND,
            packet_type: 0,
            label: kani::any::<u8>() & 0x0F,
            signal_id: kani::any(),
            body: body.to_vec(),
        };
        let mut ch = OneShotChannel {
            sdu: [0; 8],
            len: 0,
            sent_responses: 0,
            delivered: true,
        };

        let res = signalling.handle_incoming_command(&mut ch, sig);
        if let Some(d) = signalling.delay_tenths_ms {
            assert!(d <= MAX_DELAY_TENTHS_MS);
        }
        if !delay_reporting {
            assert_eq!(signalling.delay_tenths_ms, has_prev.then_some(prev_delay));
        }
        if res.is_ok() {
            assert_eq!(ch.sent_responses, 1);
        }
    }

    #[kani::proof]
    #[kani::unwind(2)]
    fn prove_delay_tenths_ms_to_frames_bounds() {
        let raw_d: u16 = kani::any();
        let rates = [8_000u32, 16_000, 32_000, 44_100, 48_000, 96_000, u32::MAX];
        let idx: usize = kani::any();
        kani::assume(idx < rates.len());
        let rate = rates[idx];

        let frames = delay_tenths_ms_to_frames(raw_d, rate);
        if raw_d == 0 {
            assert_eq!(frames, 0);
        } else if raw_d >= MAX_DELAY_TENTHS_MS {
            assert_eq!(frames, rate);
        } else {
            assert!(frames <= rate);
        }
    }

    #[kani::proof]
    #[kani::unwind(3)]
    fn prove_avdtp_poll_oversized_sdu_rejected() {
        let mut signalling = Signalling::new();
        let oversized_len: usize = kani::any();
        kani::assume(oversized_len > MAX_SDU);
        let mut bad_ch = OneShotChannel {
            sdu: [0; 8],
            len: oversized_len,
            sent_responses: 0,
            delivered: false,
        };
        assert!(signalling.poll(&mut bad_ch).is_err());
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_avdtp_capabilities_decode_arbitrary_bytes() {
        let b0: u8 = kani::any();
        let b1: u8 = kani::any();
        // Truncated 1-byte capability and 2-byte capability with empty payload.
        assert!(avdtp::Capability::decode_full(&[b0]).is_err());
        if let Ok(cap) = avdtp::Capability::decode_full(&[b0, b1]) {
            assert_eq!(b1, 0);
            assert!(cap.value.is_empty());
        }
        // Duplicate or unknown 2-byte capability lists never negotiate SBC and never panic.
        let _ = Config::from_capabilities(&[b0, 0]);
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn prove_avdtp_sbc_codec_negotiation_bounds() {
        let codec: [u8; 6] = kani::any();
        let pkt = [
            CAT_MEDIA_TRANSPORT,
            0,
            CAT_MEDIA_CODEC,
            6,
            codec[0],
            codec[1],
            codec[2],
            codec[3],
            codec[4],
            codec[5],
        ];

        if let Ok(Some(cfg)) = Config::from_capabilities(&pkt) {
            assert!(!cfg.delay_reporting);
            assert!(matches!(cfg.parameters.sample_rate, 44_100 | 48_000));
            assert!(matches!(
                cfg.parameters.channel_mode,
                SbcChannelMode::Stereo | SbcChannelMode::JointStereo
            ));
            assert_eq!(cfg.parameters.blocks, 16);
            assert_eq!(cfg.parameters.subbands, 8);
            assert_eq!(cfg.parameters.allocation, SbcAllocation::Loudness);
            assert!((2..=53).contains(&cfg.parameters.bitpool));
            assert!(cfg.parameters.validate().is_ok());

            let fl = cfg.parameters.frame_length();
            assert!(fl > 0 && fl <= SBC_MAXIMUM_FRAME_LENGTH);
            // At default L2CAP SDU 672, at least 1 SBC frame fits and payload never exceeds MAX_SDU.
            let count = ((MAX_SDU - HEADER) / fl).min(MAX_SBC_PER_PACKET);
            assert!(count >= 1);
            assert!(HEADER + count * fl <= MAX_SDU);
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_sbc_frame_header_parse_no_panic_and_bounds() {
        let hdr: [u8; 6] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= hdr.len());

        let parsed = SbcParameters::parse(&hdr[..len]);
        if len < 3 {
            assert!(parsed.is_err());
            return;
        }
        if let Ok(params) = parsed {
            assert!(params.validate().is_ok());
            assert!(matches!(params.channels(), 1 | 2));
            let fl = params.frame_length();
            assert!(fl > 0 && fl <= SBC_MAXIMUM_FRAME_LENGTH);
            assert!(params.frame_samples() <= SBC_MAXIMUM_FRAME_SAMPLES);
        }
    }
}
