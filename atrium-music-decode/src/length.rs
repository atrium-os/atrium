//! A song's length without decoding it (music.md §5, review M3 (a)): MP3
//! by counting its frame headers, WAV by its data (never past the file's
//! end), FLAC by STREAMINFO, decoding only a FLAC that doesn't say. This
//! is the length shown and the first 24-hour check; playing still counts
//! decoded frames ([`crate::Song::read`]), which can't exceed these.

use std::io::{Seek, SeekFrom};

use crate::{read_up_to, Error, ReadSeek, Song, MAX_SECONDS, RATES};

/// A song's length: `frames` at `rate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Length {
    pub rate: u32,
    pub frames: u64,
}

impl Length {
    pub fn millis(&self) -> u64 {
        self.frames * 1000 / self.rate as u64
    }
}

/// The length of the song `r`, or `TooLong` past 24 hours.
pub fn length(mut r: Box<dyn ReadSeek>) -> Result<Length, Error> {
    let mut head = [0u8; 12];
    let n = read_up_to(&mut r, &mut head)?;
    r.seek(SeekFrom::Start(0))?;
    let l = if head[..n].starts_with(b"fLaC") || head[..n].starts_with(b"OggS") || (n >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WAVE") {
        let mut s = Song::open(r)?;
        match s.declared_frames().filter(|&f| f > 0) {
            Some(frames) => Length { rate: s.format().rate, frames },
            None => {
                let mut buf = vec![0f32; 4096 * s.format().channels as usize];
                while s.read(&mut buf)? > 0 {}
                Length { rate: s.format().rate, frames: s.frames() }
            }
        }
    } else {
        mp3(r)?
    };
    if l.frames > MAX_SECONDS * l.rate as u64 {
        return Err(Error::TooLong);
    }
    Ok(l)
}

/// A window on the file, refilled as the scan moves on.
struct Window {
    r: Box<dyn ReadSeek>,
    buf: Vec<u8>,
    at: u64,
}

const WINDOW: usize = 256 << 10;
/// The most bytes between frames stepped over once the stream is found.
const MAX_JUNK: u64 = 64 << 10;

impl Window {
    fn get(&mut self, pos: u64, n: usize) -> Result<Option<&[u8]>, Error> {
        if pos < self.at || pos + n as u64 > self.at + self.buf.len() as u64 {
            self.r.seek(SeekFrom::Start(pos))?;
            self.buf.resize(WINDOW, 0);
            let got = read_up_to(&mut self.r, &mut self.buf)?;
            self.buf.truncate(got);
            self.at = pos;
        }
        let from = (pos - self.at) as usize;
        Ok(self.buf.get(from..from + n))
    }
}

/// An MPEG audio frame header: (rate, samples, bytes, the bits that must
/// match in the next frame).
pub(crate) fn header(h: &[u8]) -> Option<(u32, u32, usize, u32)> {
    const BR: [[u16; 15]; 5] = [
        [0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448],
        [0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384],
        [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320],
        [0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256],
        [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
    ];
    if h.len() < 4 || h[0] != 0xff || h[1] & 0xe0 != 0xe0 {
        return None;
    }
    let ver = (h[1] >> 3) & 3; // 0 = 2.5, 2 = 2, 3 = 1
    let layer = (h[1] >> 1) & 3; // 1 = III, 2 = II, 3 = I
    let bri = (h[2] >> 4) as usize;
    let sri = ((h[2] >> 2) & 3) as usize;
    if ver == 1 || layer == 0 || bri == 0 || bri == 15 || sri == 3 {
        return None;
    }
    let rate = [44_100, 48_000, 32_000][sri] >> match ver { 3 => 0, 2 => 1, _ => 2 };
    let table = match (ver == 3, layer) {
        (true, 3) => 0,
        (true, 2) => 1,
        (true, _) => 2,
        (false, 3) => 3,
        (false, _) => 4,
    };
    let br = BR[table][bri] as u32 * 1000;
    let pad = ((h[2] >> 1) & 1) as u32;
    let (samples, bytes) = match layer {
        3 => (384, (12 * br / rate + pad) * 4),
        2 => (1152, 144 * br / rate + pad),
        _ if ver == 3 => (1152, 144 * br / rate + pad),
        _ => (576, 72 * br / rate + pad),
    };
    let key = u32::from_be_bytes([h[0], h[1] & 0xfe, h[2] & 0x0c, 0]);
    Some((rate, samples, bytes as usize, key))
}

fn mp3(r: Box<dyn ReadSeek>) -> Result<Length, Error> {
    let mut w = Window { r, buf: Vec::new(), at: 0 };
    let mut pos = 0u64;
    // An ID3v2 tag first: its size is synchsafe (7 bits a byte).
    if let Some(h) = w.get(0, 10)? {
        if h.starts_with(b"ID3") && h[6..10].iter().all(|b| b & 0x80 == 0) {
            let size = h[6..10].iter().fold(0u64, |a, &b| a << 7 | b as u64);
            pos = 10 + size + if h[5] & 0x10 != 0 { 10 } else { 0 };
        }
    }
    let mut found: Option<(u32, u32)> = None; // rate, key
    let mut frames = 0u64;
    let mut first = true;
    // Bytes stepped over since the last frame: past MAX_JUNK once the
    // stream is found, the count stops there (no crawl through near-headers).
    let mut junk = 0u64;
    while let Some(h) = w.get(pos, 4)? {
        if found.is_some() && junk > MAX_JUNK {
            break;
        }
        let Some((rate, samples, bytes, key)) = header(h) else {
            pos += 1;
            junk += 1;
            continue;
        };
        if found.is_some_and(|(r, k)| r != rate || k != key) || bytes < 4 {
            pos += 1;
            junk += 1;
            continue;
        }
        // Until the stream is found, a frame counts only when the next
        // header agrees, or the file ends there; after, its own header must
        // match the stream's.
        let next = found.is_some() || match w.get(pos + bytes as u64, 4)? {
            None => true,
            Some(n) => n.starts_with(b"TAG") || header(n).is_some_and(|(r, _, _, k)| r == rate && k == key),
        };
        if !next {
            pos += 1;
            junk += 1;
            continue;
        }
        junk = 0;
        // The first frame may be the encoder's Xing/Info note, not sound.
        let note = first && w.get(pos, bytes.min(64))?.is_some_and(|f| f.windows(4).any(|x| x == b"Xing" || x == b"Info"));
        if !note {
            frames += samples as u64;
        }
        first = false;
        found = Some((rate, key));
        pos += bytes as u64;
        if frames > MAX_SECONDS * rate as u64 {
            return Err(Error::TooLong);
        }
    }
    match found {
        Some((rate, _)) if RATES.contains(&rate) && frames > 0 => Ok(Length { rate, frames }),
        Some((rate, _)) if !RATES.contains(&rate) => Err(Error::Unsupported(format!("{rate} Hz"))),
        _ => Err(Error::Unknown),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mpeg_headers_read_as_the_tables_say_and_bad_ones_are_not_headers() {
        // MPEG-1 layer III, 128 kbit/s, 44.1 kHz, no padding: 417 bytes.
        assert_eq!(header(&[0xff, 0xfb, 0x90, 0x00]).map(|h| (h.0, h.1, h.2)), Some((44_100, 1152, 417)));
        // The same, padded.
        assert_eq!(header(&[0xff, 0xfb, 0x92, 0x00]).map(|h| h.2), Some(418));
        // MPEG-2 layer III, 64 kbit/s, 22.05 kHz: 576 samples, 208 bytes.
        assert_eq!(header(&[0xff, 0xf3, 0x80, 0x00]).map(|h| (h.0, h.1, h.2)), Some((22_050, 576, 208)));
        for bad in [[0xff, 0xfb, 0x00, 0], [0xff, 0xfb, 0xf0, 0], [0xff, 0xfb, 0x9c, 0], [0xff, 0xe9, 0x90, 0], [0xff, 0xf9, 0x90, 0], [0xfe, 0xfb, 0x90, 0]] {
            assert_eq!(header(&bad), None, "{bad:x?}");
        }
    }

    #[test]
    fn a_stream_of_frames_past_24_hours_is_too_long_by_count() {
        // Silence frames of MPEG-2.5 layer III at 8 kHz, 8 kbit/s: 576 samples
        // in 72 bytes. 24 h at 8 kHz is 1.2 M such frames: about 86 MB.
        // Counted the same way at a smaller scale, the count is exact.
        let frame = { let mut f = vec![0u8; 72]; f[..4].copy_from_slice(&[0xff, 0xe3, 0x18, 0xc4]); f };
        assert_eq!(header(&frame).map(|h| (h.0, h.1, h.2)), Some((8_000, 576, 72)));
        let song: Vec<u8> = std::iter::repeat_n(frame.as_slice(), 1000).flatten().copied().collect();
        let l = length(Box::new(std::io::Cursor::new(song))).unwrap();
        assert_eq!(l, Length { rate: 8_000, frames: 576_000 });
        let need = (MAX_SECONDS * 8_000 / 576 + 2) as usize;
        let song: Vec<u8> = std::iter::repeat_n(frame.as_slice(), need).flatten().copied().collect();
        assert!(matches!(length(Box::new(std::io::Cursor::new(song))), Err(Error::TooLong)));
    }

    #[test]
    fn noise_between_frames_is_stepped_over_and_noise_alone_is_no_song() {
        let frame = { let mut f = vec![0u8; 72]; f[..4].copy_from_slice(&[0xff, 0xe3, 0x18, 0xc4]); f };
        let mut song = b"ID3\x03\x00\x00\x00\x00\x00\x05abcde".to_vec();
        for i in 0..10 {
            song.extend_from_slice(&frame);
            if i == 4 { song.extend_from_slice(&[0xff, 0xfb, 0x90, 0x00, 1, 2, 3]); } // a lone false header
        }
        song.extend_from_slice(b"TAG");
        song.extend_from_slice(&[0; 125]);
        assert_eq!(length(Box::new(std::io::Cursor::new(song))).unwrap().frames, 5760);
        assert!(matches!(length(Box::new(std::io::Cursor::new(vec![0xffu8; 100_000]))), Err(Error::Unknown)));
        assert!(length(Box::new(std::io::Cursor::new(Vec::new()))).is_err());
        // Past 64 KiB of junk after the stream, frames are no longer counted.
        let mut song: Vec<u8> = std::iter::repeat_n(frame.as_slice(), 3).flatten().copied().collect();
        song.extend(std::iter::repeat_n(0u8, (MAX_JUNK + 2) as usize));
        song.extend(std::iter::repeat_n(frame.as_slice(), 5).flatten().copied());
        assert_eq!(length(Box::new(std::io::Cursor::new(song))).unwrap().frames, 3 * 576);
    }
}
