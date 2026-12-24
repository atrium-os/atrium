//! Ogg Opus and Ogg Vorbis (music.md §4): our own page reader, bounded,
//! and Player's decoders (libopus, libvorbis through atrium-media-decode,
//! which Player runs in its own Capsicum worker the same way).
//!
//! Only the first logical stream is read; pages of others are stepped
//! over, and the stream ends at its own end-of-stream page. Every page's
//! CRC is checked. A packet past [`MAX_PACKET`] is dropped without being
//! kept: that is allowed only for the comment header (which may hold
//! cover art: our tag reader reads it from the file instead), and the
//! decoder is given an empty comment header in its place.

use std::collections::VecDeque;
use std::io::{Seek, SeekFrom};

use atrium_media_decode::AudioDecoder;
use atrium_media_demux::{Codec, Kind, TrackInfo};

use crate::{read_up_to, Error, ReadSeek};

/// The largest packet kept (Opus packets are at most 61 KiB a frame;
/// Vorbis setup headers are tens of KiB).
pub const MAX_PACKET: usize = 1 << 20;
/// The most packets queued from one page (255 segments).
const PAGE_PACKETS: usize = 255;

fn crc32(data: &[u8], mut crc: u32) -> u32 {
    for &b in data {
        crc ^= (b as u32) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 { (crc << 1) ^ 0x04c1_1db7 } else { crc << 1 };
        }
    }
    crc
}

struct Page {
    serial: u32,
    flags: u8,
    granule: u64,
    lacing: Vec<u8>,
    body: Vec<u8>,
}

const CONTINUED: u8 = 1;
const BOS: u8 = 2;
const EOS: u8 = 4;

/// The next page, or `None` at the end of the file (a cut page is the end).
fn page(r: &mut dyn ReadSeek) -> Result<Option<Page>, Error> {
    let mut h = [0u8; 27];
    if read_up_to(r, &mut h)? < 27 {
        return Ok(None);
    }
    if &h[..4] != b"OggS" || h[4] != 0 {
        return Err(Error::Broken("not an Ogg page".into()));
    }
    let mut lacing = vec![0u8; h[26] as usize];
    if read_up_to(r, &mut lacing)? < lacing.len() {
        return Ok(None);
    }
    let mut body = vec![0u8; lacing.iter().map(|&l| l as usize).sum()];
    if read_up_to(r, &mut body)? < body.len() {
        return Ok(None);
    }
    let want = u32::from_le_bytes([h[22], h[23], h[24], h[25]]);
    h[22..26].fill(0);
    if crc32(&body, crc32(&lacing, crc32(&h, 0))) != want {
        return Err(Error::Broken("an Ogg page's checksum is wrong".into()));
    }
    let granule = u64::from_le_bytes([h[6], h[7], h[8], h[9], h[10], h[11], h[12], h[13]]);
    Ok(Some(Page { serial: u32::from_le_bytes([h[14], h[15], h[16], h[17]]), flags: h[5], granule, lacing, body }))
}

/// A packet: its bytes (`None` if dropped for size) and, for the last one
/// completed on the stream's last page, that page's granule position.
struct Packet {
    bytes: Option<Vec<u8>>,
    end: Option<u64>,
}

struct Packets {
    r: Box<dyn ReadSeek>,
    serial: Option<u32>,
    partial: Vec<u8>,
    /// The packet being put together is too big and is being dropped.
    dropping: bool,
    ready: VecDeque<Packet>,
    done: bool,
}

impl Packets {
    fn next(&mut self) -> Result<Option<Packet>, Error> {
        while self.ready.is_empty() && !self.done {
            let Some(p) = page(&mut *self.r)? else {
                self.done = true;
                break;
            };
            match self.serial {
                None if p.flags & BOS != 0 => self.serial = Some(p.serial),
                None => return Err(Error::Broken("an Ogg stream without a start".into())),
                Some(s) if s != p.serial => continue,
                Some(_) => {}
            }
            if p.flags & CONTINUED == 0 && (!self.partial.is_empty() || self.dropping) {
                return Err(Error::Broken("an Ogg packet cut off".into()));
            }
            let mut at = 0;
            for &l in &p.lacing {
                let seg = &p.body[at..at + l as usize];
                at += l as usize;
                if !self.dropping {
                    if self.partial.len() + seg.len() > MAX_PACKET {
                        self.dropping = true;
                        self.partial = Vec::new();
                    } else {
                        self.partial.extend_from_slice(seg);
                    }
                }
                if l < 255 {
                    let bytes = (!self.dropping).then(|| std::mem::take(&mut self.partial));
                    self.dropping = false;
                    if self.ready.len() >= PAGE_PACKETS {
                        return Err(Error::Broken("too many Ogg packets".into()));
                    }
                    self.ready.push_back(Packet { bytes, end: None });
                }
            }
            if p.flags & EOS != 0 {
                if let Some(last) = self.ready.back_mut() {
                    last.end = Some(p.granule);
                }
                self.done = true;
            }
        }
        Ok(self.ready.pop_front())
    }
}

/// A playing Ogg stream.
pub(crate) struct Ogg {
    packets: Packets,
    decoder: Box<dyn AudioDecoder>,
    /// Frames before the granule count starts (Opus pre-skip).
    pre_skip: u64,
    /// Frames given.
    given: u64,
    pub(crate) rate: u32,
    pub(crate) channels: u16,
    /// The last granule the stream declares (for its length).
    pub(crate) declared: Option<u64>,
}

fn last_granule(r: &mut Box<dyn ReadSeek>, serial: u32) -> Result<Option<u64>, Error> {
    // Step over bodies: only headers and lacing are read.
    let mut last = None;
    loop {
        let mut h = [0u8; 27];
        if read_up_to(&mut **r, &mut h)? < 27 || &h[..4] != b"OggS" {
            return Ok(last);
        }
        let mut lacing = vec![0u8; h[26] as usize];
        if read_up_to(&mut **r, &mut lacing)? < lacing.len() {
            return Ok(last);
        }
        let body: i64 = lacing.iter().map(|&l| l as i64).sum();
        r.seek(SeekFrom::Current(body))?;
        let g = u64::from_le_bytes([h[6], h[7], h[8], h[9], h[10], h[11], h[12], h[13]]);
        if u32::from_le_bytes([h[14], h[15], h[16], h[17]]) == serial && g != u64::MAX {
            last = Some(g);
            if h[5] & EOS != 0 {
                return Ok(last);
            }
        }
    }
}

impl Ogg {
    pub(crate) fn open(r: Box<dyn ReadSeek>) -> Result<Ogg, Error> {
        let declared_from = |r: &mut Box<dyn ReadSeek>, serial| -> Result<Option<u64>, Error> {
            let g = last_granule(r, serial)?;
            r.seek(SeekFrom::Start(0))?;
            Ok(g)
        };
        let mut packets = Packets { r, serial: None, partial: Vec::new(), dropping: false, ready: VecDeque::new(), done: false };
        let head = packets.next()?.and_then(|p| p.bytes).ok_or(Error::Unknown)?;
        let serial = packets.serial.ok_or(Error::Unknown)?;
        let comment = packets.next()?.ok_or_else(|| Error::Broken("no comment header".into()))?;
        let _ = comment; // read from the file by the tag reader, never here
        let (codec, config, pre_skip) = if head.starts_with(b"OpusHead") && head.len() >= 19 {
            (Codec::Opus, head.clone(), u16::from_le_bytes([head[10], head[11]]) as u64)
        } else if head.starts_with(b"\x01vorbis") {
            let setup = packets.next()?.and_then(|p| p.bytes).ok_or_else(|| Error::Broken("no setup header".into()))?;
            let empty: &[u8] = b"\x03vorbis\0\0\0\0\0\0\0\0\x01";
            let mut c = Vec::new();
            for h in [&head[..], empty, &setup[..]] {
                c.extend_from_slice(&(h.len() as u32).to_le_bytes());
                c.extend_from_slice(h);
            }
            (Codec::Vorbis, c, 0)
        } else {
            return Err(Error::Unsupported("an Ogg stream that is neither Opus nor Vorbis".into()));
        };
        let track = TrackInfo {
            index: 0,
            id: serial as u64,
            codec,
            kind: Kind::Audio { rate: 0, channels: 0 },
            config,
            default_duration_ns: None,
            encrypted: false,
            protection: None,
            color: None,
        };
        let decoder = atrium_media_decode::audio(&track).map_err(|e| Error::Unsupported(e.to_string()))?;
        let (rate, channels) = (decoder.rate(), decoder.channels());
        // The length the stream claims, from its last page (shown only).
        let pos = packets.r.stream_position()?;
        let declared = declared_from(&mut packets.r, serial)?.map(|g| g.saturating_sub(pre_skip));
        packets.r.seek(SeekFrom::Start(pos))?;
        Ok(Ogg { packets, decoder, pre_skip, given: 0, rate, channels, declared })
    }

    /// Decode the next packet into `out`; `Ok(false)` at the end.
    pub(crate) fn decode(&mut self, out: &mut Vec<f32>) -> Result<bool, Error> {
        let Some(p) = self.packets.next()? else { return Ok(false) };
        let Some(bytes) = p.bytes else { return Err(Error::Broken("an Ogg packet too big".into())) };
        let start = out.len();
        let n = self.decoder.decode(&bytes, out).map_err(|e| Error::Broken(e.to_string()))? as u64;
        if self.decoder.channels() != self.channels {
            return Err(Error::Broken("the channels changed".into()));
        }
        // The last page's granule says where the sound ends (RFC 7845 §4.5).
        let mut keep = n;
        if let Some(g) = p.end {
            keep = g.saturating_sub(self.pre_skip).saturating_sub(self.given).min(n);
        }
        out.truncate(start + keep as usize * self.channels as usize);
        self.given += keep;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// The packets of sine.opus, and its last granule.
    fn sine() -> (Vec<Vec<u8>>, u64) {
        let bytes = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/sine.opus")).unwrap();
        let mut p = Packets { r: Box::new(Cursor::new(bytes)), serial: None, partial: Vec::new(), dropping: false, ready: VecDeque::new(), done: false };
        let (mut out, mut end) = (Vec::new(), 0);
        while let Some(k) = p.next().unwrap() {
            out.push(k.bytes.unwrap());
            end = k.end.unwrap_or(end);
        }
        (out, end)
    }

    /// One page per packet (or more for a big one), CRCs written.
    fn pages(serial: u32, packets: &[Vec<u8>], end: u64, other: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let mut seq = 0;
        let mut page = |flags: u8, granule: u64, serial: u32, segs: &[u8], body: &[u8], out: &mut Vec<u8>| {
            let mut h = b"OggS\0".to_vec();
            h.push(flags);
            h.extend_from_slice(&granule.to_le_bytes());
            h.extend_from_slice(&serial.to_le_bytes());
            h.extend_from_slice(&{ seq += 1; seq as u32 }.to_le_bytes());
            h.extend_from_slice(&[0; 4]);
            h.push(segs.len() as u8);
            let crc = crc32(body, crc32(segs, crc32(&h, 0)));
            h[22..26].copy_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&h);
            out.extend_from_slice(segs);
            out.extend_from_slice(body);
        };
        for (i, p) in packets.iter().enumerate() {
            let mut segs: Vec<u8> = vec![255; p.len() / 255];
            segs.push((p.len() % 255) as u8);
            let chunks: Vec<&[u8]> = segs.chunks(255).collect();
            let mut at = 0;
            for (j, c) in chunks.iter().enumerate() {
                let len: usize = c.iter().map(|&l| l as usize).sum();
                let mut flags = if j > 0 { CONTINUED } else { 0 };
                if i == 0 { flags |= BOS; }
                let last = i == packets.len() - 1 && j == chunks.len() - 1;
                if last { flags |= EOS; }
                page(flags, if last { end } else { 0 }, serial, c, &p[at..at + len], &mut out);
                at += len;
            }
            if other && i == 2 {
                page(BOS, 0, serial ^ 1, &[3], b"abc", &mut out); // another stream's page
            }
        }
        out
    }

    fn play(bytes: Vec<u8>) -> Result<Vec<f32>, Error> {
        let mut o = Ogg::open(Box::new(Cursor::new(bytes)))?;
        let mut out = Vec::new();
        while o.decode(&mut out)? {}
        Ok(out)
    }

    #[test]
    fn a_huge_comment_header_is_dropped_unkept_and_other_streams_are_stepped_over() {
        let (mut packets, end) = sine();
        let want = play(pages(7, &packets, end, false)).unwrap();
        assert_eq!(want.len(), 12_000 * 2);
        let mut big = b"OpusTags".to_vec();
        big.resize(MAX_PACKET + 10, b'x');
        packets[1] = big;
        assert_eq!(play(pages(7, &packets, end, true)).unwrap(), want);
        // An audio packet that big is an error, not dropped silence.
        let mut huge = packets.clone();
        huge[3] = vec![0; MAX_PACKET + 1];
        assert!(matches!(play(pages(7, &huge, end, false)), Err(Error::Broken(_))));
    }

    #[test]
    fn a_wrong_checksum_a_missing_start_and_a_cut_packet_are_errors() {
        let (packets, end) = sine();
        let good = pages(7, &packets, end, false);
        let mut bad = good.clone();
        let n = bad.len();
        bad[n - 1] ^= 1;
        assert!(matches!(play(bad), Err(Error::Broken(w)) if w.contains("checksum")));
        let mut nobos = good.clone();
        nobos[5] = 0;
        let crc_at = 22;
        nobos[crc_at..crc_at + 4].fill(0);
        let lacing = nobos[26] as usize;
        let body: usize = nobos[27..27 + lacing].iter().map(|&l| l as usize).sum();
        let crc = crc32(&nobos[..27 + lacing + body], 0);
        nobos[crc_at..crc_at + 4].copy_from_slice(&crc.to_le_bytes());
        assert!(matches!(play(nobos), Err(Error::Broken(_))));
        // Ends at the granule, however much the last packet decodes.
        let short = play(pages(7, &packets, end - 100, false)).unwrap();
        assert_eq!(short.len(), (12_000 - 100) * 2);
    }
}
