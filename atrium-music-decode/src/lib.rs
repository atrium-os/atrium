//! Song decoders (music.md §4): FLAC (claxon), MP3 (nanomp3, a safe port of
//! minimp3) and WAV (our own reader, PCM and float only), each giving
//! interleaved f32 PCM. Everything here reads hostile bytes and runs only
//! in Music's worker (MU-M1); it still keeps its own bounds: 1 to 8
//! channels, 8 to 192 kHz, and a song longer than 24 hours by its decoded
//! samples is refused, whatever its header says (music.md §5).
#![forbid(unsafe_code)]

use std::io::{Read, Seek, SeekFrom};

mod length;
mod ogg;
pub use length::{length, Length};

/// The longest song played, in seconds, by samples decoded.
pub const MAX_SECONDS: u64 = 24 * 3600;
pub const MAX_CHANNELS: u16 = 8;
pub const RATES: std::ops::RangeInclusive<u32> = 8_000..=192_000;
/// The most RIFF chunks looked at before `data`.
pub const MAX_WAV_CHUNKS: usize = 64;

/// What a song decodes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub rate: u32,
    pub channels: u16,
}

#[derive(Debug)]
pub enum Error {
    /// Not a FLAC, MP3 or WAV this reads.
    Unknown,
    /// Its rate, channels or sample format are outside what is played.
    Unsupported(String),
    /// Past [`MAX_SECONDS`] of decoded samples.
    TooLong,
    /// The stream is broken.
    Broken(String),
    Io(std::io::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Unknown => f.write_str("not a song this plays (FLAC, MP3, WAV)"),
            Error::Unsupported(w) => write!(f, "not played: {w}"),
            Error::TooLong => f.write_str("longer than 24 hours"),
            Error::Broken(w) => write!(f, "broken: {w}"),
            Error::Io(e) => write!(f, "{e}"),
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self { Error::Io(e) }
}

/// A song being decoded.
pub struct Song {
    format: Format,
    inner: Inner,
    /// Frames (samples per channel) given so far.
    frames: u64,
    /// What the container says the length is, in frames, if anything.
    declared: Option<u64>,
    /// The most frames given: [`MAX_SECONDS`] at its rate.
    most: u64,
}

// One song a process: the size of the biggest decoder doesn't matter.
#[allow(clippy::large_enum_variant)]
enum Inner {
    Flac { reader: claxon::FlacReader<Box<dyn ReadSeek>>, bits: u32, left: Vec<f32>, buf: Vec<i32> },
    Mp3(nanomp3::Reader<Box<dyn ReadSeek>, f32>),
    Wav(Wav),
    Ogg { ogg: Box<ogg::Ogg>, left: Vec<f32> },
}

pub trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}

fn check(rate: u32, channels: u32) -> Result<Format, Error> {
    if !RATES.contains(&rate) {
        return Err(Error::Unsupported(format!("{rate} Hz")));
    }
    if channels == 0 || channels > MAX_CHANNELS as u32 {
        return Err(Error::Unsupported(format!("{channels} channels")));
    }
    Ok(Format { rate, channels: channels as u16 })
}

impl Song {
    /// Open `r`, by what its first bytes say it is.
    pub fn open(r: Box<dyn ReadSeek>) -> Result<Song, Error> {
        let mut s = Song::open_any(r)?;
        s.most = MAX_SECONDS * s.format.rate as u64;
        Ok(s)
    }

    fn open_any(mut r: Box<dyn ReadSeek>) -> Result<Song, Error> {
        let mut head = [0u8; 12];
        let n = read_up_to(&mut r, &mut head)?;
        r.seek(SeekFrom::Start(0))?;
        let head = &head[..n];
        if head.starts_with(b"fLaC") {
            let opts = claxon::FlacReaderOptions { metadata_only: false, read_vorbis_comment: false };
            let reader = claxon::FlacReader::new_ext(r, opts).map_err(|e| Error::Broken(e.to_string()))?;
            let si = reader.streaminfo();
            let format = check(si.sample_rate, si.channels)?;
            if !(4..=32).contains(&si.bits_per_sample) {
                return Err(Error::Unsupported(format!("{} bits", si.bits_per_sample)));
            }
            return Ok(Song { format, declared: si.samples, frames: 0, most: 0, inner: Inner::Flac { reader, bits: si.bits_per_sample, left: Vec::new(), buf: Vec::new() } });
        }
        if head.starts_with(b"OggS") {
            let ogg = ogg::Ogg::open(r)?;
            let format = check(ogg.rate, ogg.channels as u32)?;
            let declared = ogg.declared;
            return Ok(Song { format, declared, frames: 0, most: 0, inner: Inner::Ogg { ogg: Box::new(ogg), left: Vec::new() } });
        }
        if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WAVE" {
            let wav = Wav::open(r)?;
            let format = check(wav.rate, wav.channels as u32)?;
            let declared = Some(wav.left / wav.frame_bytes() as u64);
            return Ok(Song { format, declared, frames: 0, most: 0, inner: Inner::Wav(wav) });
        }
        let reader = nanomp3::Reader::<_, f32>::new(r).map_err(|e| Error::Broken(e.to_string()))?;
        let Some(ch) = reader.channels() else { return Err(Error::Unknown) };
        let format = check(reader.sample_rate(), ch.num() as u32)?;
        Ok(Song { format, declared: reader.total_samples(), frames: 0, most: 0, inner: Inner::Mp3(reader) })
    }

    pub fn format(&self) -> Format { self.format }

    /// The length the song's own header claims, in frames: for showing
    /// only, never for a bound.
    pub fn declared_frames(&self) -> Option<u64> { self.declared }

    /// Frames given so far.
    pub fn frames(&self) -> u64 { self.frames }

    /// Fill `out` with interleaved samples (a whole number of frames);
    /// `Ok(0)` at the end.
    pub fn read(&mut self, out: &mut [f32]) -> Result<usize, Error> {
        let ch = self.format.channels as usize;
        let want = out.len() / ch * ch;
        if want == 0 {
            return Ok(0);
        }
        let n = match &mut self.inner {
            Inner::Flac { reader, bits, left, buf } => {
                while left.is_empty() {
                    let block = reader.blocks().read_next_or_eof(std::mem::take(buf)).map_err(|e| Error::Broken(e.to_string()))?;
                    let Some(block) = block else { return Ok(0) };
                    if block.channels() as usize != ch {
                        return Err(Error::Broken("the channels changed".into()));
                    }
                    let scale = 1.0 / (1u64 << (*bits - 1)) as f32;
                    for i in 0..block.duration() {
                        for c in 0..ch as u32 {
                            left.push(block.sample(c, i) as f32 * scale);
                        }
                    }
                    *buf = block.into_buffer();
                }
                let n = want.min(left.len());
                out[..n].copy_from_slice(&left[..n]);
                left.drain(..n);
                n
            }
            Inner::Mp3(r) => {
                let n = r.read(&mut out[..want]).map_err(|e| Error::Broken(e.to_string()))?;
                if r.channels().is_some_and(|c| c.num() as usize != ch) {
                    return Err(Error::Broken("the channels changed".into()));
                }
                n
            }
            Inner::Wav(w) => w.read(&mut out[..want])?,
            Inner::Ogg { ogg, left } => {
                while left.is_empty() {
                    if !ogg.decode(left)? {
                        return Ok(0);
                    }
                }
                let n = want.min(left.len());
                out[..n].copy_from_slice(&left[..n]);
                left.drain(..n);
                n
            }
        };
        self.frames += (n / ch) as u64;
        if self.frames > self.most {
            return Err(Error::TooLong);
        }
        Ok(n)
    }
}

fn read_up_to<R: Read + ?Sized>(r: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
}

/// A WAV file's PCM: integer 8 (unsigned), 16, 24 or 32 bits, or float 32.
struct Wav {
    r: Box<dyn ReadSeek>,
    rate: u32,
    channels: u16,
    bits: u16,
    float: bool,
    /// Bytes of `data` left.
    left: u64,
}

impl Wav {
    fn open(mut r: Box<dyn ReadSeek>) -> Result<Wav, Error> {
        let broken = |w: &str| Error::Broken(w.to_string());
        r.seek(SeekFrom::Start(12))?;
        let mut fmt: Option<(u16, u16, u32, u16)> = None;
        for _ in 0..MAX_WAV_CHUNKS {
            let mut h = [0u8; 8];
            if read_up_to(&mut r, &mut h)? < 8 {
                return Err(broken("no data chunk"));
            }
            let len = u32::from_le_bytes([h[4], h[5], h[6], h[7]]) as u64;
            match &h[..4] {
                b"fmt " => {
                    if !(16..=40).contains(&len) {
                        return Err(broken("a fmt chunk of an odd size"));
                    }
                    let mut f = [0u8; 40];
                    let f = &mut f[..len as usize];
                    if read_up_to(&mut r, f)? < f.len() {
                        return Err(broken("the fmt chunk is cut"));
                    }
                    let mut tag = u16::from_le_bytes([f[0], f[1]]);
                    if tag == 0xFFFE && len >= 26 {
                        tag = u16::from_le_bytes([f[24], f[25]]); // the subformat's first two bytes
                    }
                    let channels = u16::from_le_bytes([f[2], f[3]]);
                    let rate = u32::from_le_bytes([f[4], f[5], f[6], f[7]]);
                    let bits = u16::from_le_bytes([f[14], f[15]]);
                    fmt = Some((tag, channels, rate, bits));
                    if len % 2 == 1 { r.seek(SeekFrom::Current(1))?; }
                }
                b"data" => {
                    let Some((tag, channels, rate, bits)) = fmt else { return Err(broken("data before fmt")) };
                    let float = match (tag, bits) {
                        (1, 8 | 16 | 24 | 32) => false,
                        (3, 32) => true,
                        _ => return Err(Error::Unsupported(format!("WAV format {tag}, {bits} bits"))),
                    };
                    // A cut last frame is dropped by read; the bounds on
                    // channels and rate are Song's.
                    return Ok(Wav { r, rate, channels, bits, float, left: len });
                }
                _ => { r.seek(SeekFrom::Current((len + (len & 1)) as i64))?; }
            }
        }
        Err(broken("too many chunks before the data"))
    }

    fn frame_bytes(&self) -> usize { (self.bits as usize / 8) * self.channels.max(1) as usize }

    fn read(&mut self, out: &mut [f32]) -> Result<usize, Error> {
        let bps = self.bits as usize / 8;
        let fb = self.frame_bytes();
        let frames = (out.len() / self.channels as usize).min((self.left / fb as u64) as usize);
        let mut bytes = vec![0u8; frames * fb];
        let got = read_up_to(&mut self.r, &mut bytes)?;
        let got = got / fb * fb;
        self.left -= got as u64;
        if got < bytes.len() {
            self.left = 0; // the file ends early: what came is played
        }
        for (i, s) in bytes[..got].chunks_exact(bps).enumerate() {
            out[i] = match (bps, self.float) {
                (1, _) => (s[0] as f32 - 128.0) / 128.0,
                (2, _) => i16::from_le_bytes([s[0], s[1]]) as f32 / 32768.0,
                (3, _) => (i32::from_le_bytes([0, s[0], s[1], s[2]]) >> 8) as f32 / 8_388_608.0,
                (4, false) => i32::from_le_bytes([s[0], s[1], s[2], s[3]]) as f32 / 2_147_483_648.0,
                (4, true) => {
                    let v = f32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                    if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 }
                }
                _ => 0.0,
            };
        }
        Ok(got / bps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn wav(rate: u32, channels: u16, bits: u16, tag: u16, data: &[u8]) -> Vec<u8> {
        let mut v = b"RIFF\0\0\0\0WAVE".to_vec();
        v.extend_from_slice(b"LIST\x03\0\0\0abc\0"); // an odd chunk, padded, skipped
        v.extend_from_slice(b"fmt \x10\0\0\0");
        v.extend_from_slice(&tag.to_le_bytes());
        v.extend_from_slice(&channels.to_le_bytes());
        v.extend_from_slice(&rate.to_le_bytes());
        v.extend_from_slice(&(rate * channels as u32 * bits as u32 / 8).to_le_bytes());
        v.extend_from_slice(&(channels * bits / 8).to_le_bytes());
        v.extend_from_slice(&bits.to_le_bytes());
        v.extend_from_slice(b"data");
        v.extend_from_slice(&(data.len() as u32).to_le_bytes());
        v.extend_from_slice(data);
        v
    }

    fn all(bytes: Vec<u8>) -> Result<(Format, Vec<f32>), Error> {
        let mut s = Song::open(Box::new(Cursor::new(bytes)))?;
        let mut out = Vec::new();
        let mut buf = vec![0f32; 1000];
        loop {
            match s.read(&mut buf)? {
                0 => return Ok((s.format(), out)),
                n => out.extend_from_slice(&buf[..n]),
            }
        }
    }

    #[test]
    fn wav_pcm_and_float_decode_and_odd_ones_are_refused() {
        let d: Vec<u8> = [0i16, 16384, -32768, 32767].iter().flat_map(|s| s.to_le_bytes()).collect();
        let (f, pcm) = all(wav(44_100, 2, 16, 1, &d)).unwrap();
        assert_eq!(f, Format { rate: 44_100, channels: 2 });
        assert_eq!(pcm, [0.0, 0.5, -1.0, 32767.0 / 32768.0]);
        let d: Vec<u8> = [0.25f32, f32::NAN, 7.0].iter().flat_map(|s| s.to_le_bytes()).collect();
        assert_eq!(all(wav(48_000, 1, 32, 3, &d)).unwrap().1, [0.25, 0.0, 1.0]);
        let d24 = [0x00, 0x00, 0x80, 0xff, 0xff, 0x7f];
        assert_eq!(all(wav(48_000, 1, 24, 1, &d24)).unwrap().1, [-1.0, 8_388_607.0 / 8_388_608.0]);
        // A cut last frame is dropped; the file's claim of more is not believed.
        let mut cut = wav(8_000, 2, 16, 1, &[1, 0, 2, 0, 3]);
        let n = cut.len();
        cut[n - 9..n - 5].copy_from_slice(&1000u32.to_le_bytes());
        assert_eq!(all(cut).unwrap().1.len(), 2);
        assert!(matches!(all(wav(4_000, 1, 16, 1, &[0, 0])), Err(Error::Unsupported(_))));
        assert!(matches!(all(wav(44_100, 9, 16, 1, &[0; 18])), Err(Error::Unsupported(_))));
        assert!(matches!(all(wav(44_100, 1, 12, 1, &[0; 4])), Err(Error::Unsupported(_))));
        assert!(matches!(all(wav(44_100, 1, 16, 2, &[0; 4])), Err(Error::Unsupported(_))), "ADPCM");
        let mut many = b"RIFF\0\0\0\0WAVE".to_vec();
        for _ in 0..100 { many.extend_from_slice(b"junk\0\0\0\0"); }
        assert!(matches!(all(many), Err(Error::Broken(_))));
    }

    #[test]
    fn a_song_past_24_hours_of_samples_is_refused_whatever_its_header_says() {
        // 8 kHz mono 8-bit, its data chunk saying "as long as it goes"; the
        // bound counts samples given, so a smaller one shows it here.
        let mut v = wav(8_000, 1, 8, 1, &[]);
        let n = v.len();
        v[n - 4..].copy_from_slice(&u32::MAX.to_le_bytes());
        v.extend_from_slice(&vec![128u8; 3 * 8_000 + 1]);
        let mut s = Song::open(Box::new(Cursor::new(v))).unwrap();
        assert_eq!(s.most, MAX_SECONDS * 8_000);
        s.most = 3 * 8_000;
        let mut buf = vec![0f32; 1 << 20];
        let r = loop {
            match s.read(&mut buf) { Ok(0) => break Ok(()), Ok(_) => {}, Err(e) => break Err(e) }
        };
        assert!(matches!(r, Err(Error::TooLong)), "{r:?}");
    }

    #[test]
    fn garbage_and_truncations_are_errors_never_panics() {
        assert!(Song::open(Box::new(Cursor::new(b"hello".to_vec()))).is_err());
        assert!(Song::open(Box::new(Cursor::new(Vec::new()))).is_err());
        let flac = b"fLaC\0\0\0\x22".to_vec();
        assert!(Song::open(Box::new(Cursor::new(flac))).is_err());
        let good = wav(44_100, 2, 16, 1, &[1u8; 64]);
        for cut in 0..good.len() {
            let _ = all(good[..cut].to_vec());
        }
        for i in 0..good.len() {
            for b in [0u8, 0xff, 0x7f] {
                let mut v = good.clone();
                v[i] = b;
                let _ = all(v);
            }
        }
    }
}
