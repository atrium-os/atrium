//! An app's pictures (dev-tools.md §3.5, app-composition.md C6).
//!
//! The pictures and icons in an app's bundle (`assets/`) are decoded by the
//! system's image decoder, `org.atrium.image-decode`: navigator-image's
//! decoders (PNG, JPEG, GIF, WebP, strict-profile SVG) in a jail of their
//! own, as the system's uid, with no capability. The core hands it an open
//! file and gets RGBA pixels back, so it never parses image bytes and needs
//! no worker of its own for its own pictures. The manifest names it:
//!
//! ```toml
//! [capabilities]
//! decoders = ["image"]
//! ```
//!
//! ```ignore
//! let icon = atrium_assets::image("app.svg", 64, 64)?;   // drawn at 64×64
//! let photo = atrium_assets::image("welcome.jpg", 800, 600)?;
//! ```
//!
//! What comes back is checked here as well: its size within the box asked
//! for, and exactly width × height × 4 bytes.

use std::fs::File;
use std::path::PathBuf;
use std::time::Duration;

use atrium_message::Message;
pub use atrium_worker::Error as WorkerError;

/// The largest box a picture is decoded into, per side.
pub const MAX_SIDE: u32 = 4096;

/// What the decoder is asked: the box to fit the picture in, one scale for
/// both sides. A raster picture is never made larger than it is; an SVG is
/// drawn at the largest size of its shape that fits.
#[derive(Message, Debug, Clone, PartialEq, Eq)]
#[message(version = 1)]
pub struct Decode {
    #[message(min = 1, max = 4096)]
    pub max_width: u32,
    #[message(min = 1, max = 4096)]
    pub max_height: u32,
}

/// A decoded picture: RGBA8, rows top to bottom, not premultiplied.
#[derive(Message, Clone, PartialEq, Eq)]
#[message(version = 1)]
pub struct Picture {
    #[message(min = 1, max = 4096)]
    pub width: u32,
    #[message(min = 1, max = 4096)]
    pub height: u32,
    #[message(max_len = 67108864)]
    pub rgba: Vec<u8>,
}

/// [`Decode`], asking for the picture's own size as well. It is a frame of
/// version 2, so the one decoder serves both: a version-1 call gets a
/// [`Picture`], a version-2 call a [`PictureSized`]. A decoder older than
/// this refuses it, and [`Decoder::decode_sized`] falls back to [`Decode`].
#[derive(Message, Debug, Clone, PartialEq, Eq)]
#[message(version = 2)]
pub struct DecodeSized {
    #[message(min = 1, max = 4096)]
    pub max_width: u32,
    #[message(min = 1, max = 4096)]
    pub max_height: u32,
}

/// The answer to [`DecodeSized`]: a [`Picture`] and its own size before it
/// was fitted to the box (a viewer's "actual size"; an SVG's is its
/// declared size).
#[derive(Message, Clone, PartialEq, Eq)]
#[message(version = 2)]
pub struct PictureSized {
    #[message(min = 1, max = 4096)]
    pub width: u32,
    #[message(min = 1, max = 4096)]
    pub height: u32,
    #[message(max_len = 67108864)]
    pub rgba: Vec<u8>,
    #[message(min = 1, max = 1048576)]
    pub natural_width: u32,
    #[message(min = 1, max = 1048576)]
    pub natural_height: u32,
}

/// [`DecodeSized`], asking also for what the picture's own data says of
/// it (photos.md §3): when it was taken and how it is turned. A frame of
/// version 3; a decoder older than this refuses it.
#[derive(Message, Debug, Clone, PartialEq, Eq)]
#[message(version = 3)]
pub struct DecodeFacts {
    #[message(min = 1, max = 4096)]
    pub max_width: u32,
    #[message(min = 1, max = 4096)]
    pub max_height: u32,
}

/// The answer to [`DecodeFacts`]: a [`PictureSized`], the pixels as
/// stored (not yet turned), with `taken`, the EXIF date and time it was
/// taken, `YYYY:MM:DD HH:MM:SS` in the camera's own time or empty, where
/// it came from (`taken_from`), and
/// `orientation`, EXIF's 1 to 8 or 0 for none.
#[derive(Message, Clone, PartialEq, Eq)]
#[message(version = 3)]
pub struct PictureFacts {
    #[message(min = 1, max = 4096)]
    pub width: u32,
    #[message(min = 1, max = 4096)]
    pub height: u32,
    #[message(max_len = 67108864)]
    pub rgba: Vec<u8>,
    #[message(min = 1, max = 1048576)]
    pub natural_width: u32,
    #[message(min = 1, max = 1048576)]
    pub natural_height: u32,
    #[message(max_len = 19)]
    pub taken: String,
    #[message(min = 0, max = 8)]
    pub orientation: u32,
    /// Where `taken` came from: 0 none, 1 DateTimeOriginal (taken), 2
    /// DateTime (last changed).
    #[message(min = 0, max = 2)]
    pub taken_from: u32,
}

impl std::fmt::Debug for PictureFacts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PictureFacts {}x{} of {}x{} taken {:?} orientation {} ({} bytes)",
            self.width, self.height, self.natural_width, self.natural_height, self.taken, self.orientation, self.rgba.len())
    }
}

/// Whether `t` is EXIF's date and time, `YYYY:MM:DD HH:MM:SS`, digits in
/// range (a month 01 to 12, a day 01 to 31, an hour 00 to 23, ...).
pub fn is_exif_time(t: &str) -> bool {
    let b = t.as_bytes();
    if b.len() != 19 || b[4] != b':' || b[7] != b':' || b[10] != b' ' || b[13] != b':' || b[16] != b':' {
        return false;
    }
    let num = |i: usize, n: usize| -> Option<u32> {
        b[i..i + n].iter().try_fold(0u32, |a, c| c.is_ascii_digit().then(|| a * 10 + u32::from(c - b'0')))
    };
    matches!((num(0, 4), num(5, 2), num(8, 2), num(11, 2), num(14, 2), num(17, 2)),
        (Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(s))
            if y >= 1800 && (1..=12).contains(&mo) && (1..=31).contains(&d) && h < 24 && mi < 60 && s < 61)
}

impl PictureSized {
    /// The picture, and its own size.
    pub fn split(self) -> (Picture, (u32, u32)) {
        (Picture { width: self.width, height: self.height, rgba: self.rgba }, (self.natural_width, self.natural_height))
    }
}

impl std::fmt::Debug for PictureSized {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PictureSized {}x{} of {}x{} ({} bytes)", self.width, self.height, self.natural_width, self.natural_height, self.rgba.len())
    }
}

/// Largest natural side a [`PictureSized`] reports.
pub const MAX_NATURAL_SIDE: u32 = 1 << 20;

impl std::fmt::Debug for Picture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Picture {}x{} ({} bytes)", self.width, self.height, self.rgba.len())
    }
}

/// Why there's no picture.
#[derive(Debug)]
pub enum Error {
    /// The name isn't a file name in `assets/`.
    Name(String),
    /// The file isn't there (or can't be opened).
    Open(std::io::Error),
    /// The box is empty or larger than [`MAX_SIDE`].
    Size(u32, u32),
    /// The decoder refused it or couldn't be reached.
    Decoder(WorkerError),
    /// The decoder's answer doesn't fit what was asked.
    Answer(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Name(n) => write!(f, "{n:?} is not a file name in assets/"),
            Error::Open(e) => write!(f, "assets: {e}"),
            Error::Size(w, h) => write!(f, "a box of {w}x{h}: each side 1 to {MAX_SIDE}"),
            Error::Decoder(e) => write!(f, "image decoder: {e}"),
            Error::Answer(why) => write!(f, "image decoder's answer: {why}"),
        }
    }
}
impl std::error::Error for Error {}

/// How long a decode may take.
pub const TIMEOUT: Duration = Duration::from_secs(20);

/// Where the bundle's pictures are: `$ATRIUM_APP_ROOT/assets` (`/assets`
/// in the app's jail, where the bundle is).
pub fn assets_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("ATRIUM_APP_ROOT").unwrap_or_else(|| "/".into())).join("assets")
}

/// Byte-level validator for an asset path in `assets/`: 1..=255 bytes of
/// `A-Z a-z 0-9 . _ - /` segments, none empty, `.`, or `..`.
pub fn valid_name_bytes(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.len() > 255 {
        return false;
    }
    let mut seg_start = 0usize;
    let mut i = 0usize;
    while i <= bytes.len() {
        if i == bytes.len() || bytes[i] == b'/' {
            let seg = &bytes[seg_start..i];
            if seg.is_empty() || seg == b"." || seg == b".." {
                return false;
            }
            seg_start = i + 1;
        } else {
            let b = bytes[i];
            if !(b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) {
                return false;
            }
        }
        i += 1;
    }
    true
}

/// Returns `true` iff both dimensions are in `1..=MAX_SIDE`.
pub fn is_valid_decode_box(max_width: u32, max_height: u32) -> bool {
    (1..=MAX_SIDE).contains(&max_width) && (1..=MAX_SIDE).contains(&max_height)
}

/// Computes `width * height * 4` for a decoded RGBA8 image with dimensions in `1..=MAX_SIDE`.
pub fn checked_rgba_len(width: u32, height: u32) -> Option<usize> {
    if !is_valid_decode_box(width, height) {
        return None;
    }
    (width as usize).checked_mul(height as usize)?.checked_mul(4)
}

/// A name in `assets/`: one or more path parts of `A-Z a-z 0-9 . _ -`,
/// none of them `.` or `..`, joined by `/`.
pub fn valid_name(name: &str) -> bool {
    valid_name_bytes(name.as_bytes())
}

/// The bundle's picture `name` (in `assets/`), fitted into `max_width` ×
/// `max_height`, by a decoder of its own.
pub fn image(name: &str, max_width: u32, max_height: u32) -> Result<Picture, Error> {
    let f = open(name)?;
    decode(f, max_width, max_height)
}

/// A picture from an open file (one the person picked, say), decoded the
/// same way.
pub fn decode(file: File, max_width: u32, max_height: u32) -> Result<Picture, Error> {
    sized(max_width, max_height)?;
    Decoder::new()?.decode(file, max_width, max_height)
}

fn sized(max_width: u32, max_height: u32) -> Result<(), Error> {
    if !is_valid_decode_box(max_width, max_height) {
        return Err(Error::Size(max_width, max_height));
    }
    Ok(())
}

fn open(name: &str) -> Result<File, Error> {
    if !valid_name(name) {
        return Err(Error::Name(name.into()));
    }
    File::open(assets_dir().join(name)).map_err(Error::Open)
}

/// One decoder for many pictures (a jail is started once, not per
/// picture). After a picture it couldn't answer for (a crash, a limit,
/// the time), it is done: make another.
pub struct Decoder {
    session: atrium_worker::Session,
}

impl Decoder {
    pub fn new() -> Result<Decoder, Error> {
        let mut session = atrium_worker::system("image", TIMEOUT).map_err(Error::Decoder)?;
        // The largest answer: a full box and the frame around it.
        session.set_max_answer((MAX_SIDE as usize * MAX_SIDE as usize * 4) + 64);
        Ok(Decoder { session })
    }

    /// As [`image`], on this decoder.
    pub fn image(&mut self, name: &str, max_width: u32, max_height: u32) -> Result<Picture, Error> {
        let f = open(name)?;
        self.decode(f, max_width, max_height)
    }

    /// As [`decode`], on this decoder.
    pub fn decode(&mut self, file: File, max_width: u32, max_height: u32) -> Result<Picture, Error> {
        sized(max_width, max_height)?;
        let p: Picture = self.session.call(&Decode { max_width, max_height }, Some(file)).map_err(Error::Decoder)?;
        check(&p, max_width, max_height)?;
        Ok(p)
    }

    /// As [`decode`](Self::decode), with the picture's own size. From a
    /// decoder older than [`DecodeSized`], which refuses the call, the
    /// picture comes from [`Decode`] and its size is `None`.
    pub fn decode_sized(&mut self, file: File, max_width: u32, max_height: u32) -> Result<(Picture, Option<(u32, u32)>), Error> {
        sized(max_width, max_height)?;
        let again = file.try_clone().map_err(Error::Open)?;
        match self.session.call::<DecodeSized, PictureSized>(&DecodeSized { max_width, max_height }, Some(file)) {
            Ok(a) => {
                let (p, natural) = a.split();
                check(&p, max_width, max_height)?;
                check_natural(natural)?;
                Ok((p, Some(natural)))
            }
            Err(WorkerError::Worker(why)) if is_version_refusal(&why) => {
                Ok((self.decode(again, max_width, max_height)?, None))
            }
            Err(e) => Err(Error::Decoder(e)),
        }
    }
}

/// What a picture's own data says of it, from [`Decoder::decode_facts`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Facts {
    /// EXIF's `YYYY:MM:DD HH:MM:SS`, checked by [`is_exif_time`].
    pub taken: Option<String>,
    /// EXIF's 1 to 8.
    pub orientation: Option<u8>,
    /// Whether `taken` is when it was taken (DateTimeOriginal) rather than
    /// when the file was last changed (DateTime): label it so.
    pub original: bool,
}

impl Decoder {
    /// As [`decode_sized`](Self::decode_sized), with the [`Facts`]. From
    /// a decoder older than [`DecodeFacts`] the facts are empty.
    pub fn decode_facts(&mut self, file: File, max_width: u32, max_height: u32) -> Result<(Picture, Option<(u32, u32)>, Facts), Error> {
        sized(max_width, max_height)?;
        let again = file.try_clone().map_err(Error::Open)?;
        match self.session.call::<DecodeFacts, PictureFacts>(&DecodeFacts { max_width, max_height }, Some(file)) {
            Ok(a) => {
                let natural = (a.natural_width, a.natural_height);
                let taken = match a.taken.as_str() {
                    "" => None,
                    t if is_exif_time(t) => Some(a.taken.clone()),
                    t => return Err(Error::Answer(format!("taken {t:?} is not a date and time"))),
                };
                let orientation = match a.orientation {
                    0 => None,
                    o => Some(o as u8), // 1..=8 by the message's bounds
                };
                let original = match (a.taken_from, taken.is_some()) {
                    (0, false) => false,
                    (1, true) => true,
                    (2, true) => false,
                    (k, _) => return Err(Error::Answer(format!("taken_from {k} doesn't fit the date"))),
                };
                let p = Picture { width: a.width, height: a.height, rgba: a.rgba };
                check(&p, max_width, max_height)?;
                check_natural(natural)?;
                Ok((p, Some(natural), Facts { taken, orientation, original }))
            }
            Err(WorkerError::Worker(why)) if is_version_refusal_of(&why, 3) => {
                let (p, n) = self.decode_sized(again, max_width, max_height)?;
                Ok((p, n, Facts::default()))
            }
            Err(e) => Err(Error::Decoder(e)),
        }
    }
}

/// A decoder older than version `v`'s words for it: a version it doesn't
/// know, expecting a lower one.
fn is_version_refusal_of(why: &str, v: u64) -> bool {
    why.strip_prefix("call: version ").and_then(|r| r.split_once(", expected ")).is_some_and(|(_, e)| e.parse::<u64>().is_ok_and(|e| e < v))
}

#[cfg(test)]
mod facts_tests {
    use super::*;

    #[test]
    fn exif_times_are_checked_digit_by_digit() {
        assert!(is_exif_time("2024:07:14 18:03:59"));
        for t in ["2024:07:14 18:03:5", "2024-07-14 18:03:59", "2024:00:14 18:03:59", "2024:07:32 18:03:59",
                  "2024:07:14 24:03:59", "0000:07:14 18:03:59", "2024:07:14 18:0\u{1}:59", "２024:07:14 18:03:5"] {
            assert!(!is_exif_time(t), "{t:?}");
        }
    }

    #[test]
    fn an_older_decoder_is_told_by_its_refusal() {
        assert!(is_version_refusal_of("call: version 3, expected 1", 3));
        assert!(is_version_refusal_of("call: version 3, expected 2", 3));
        assert!(!is_version_refusal_of("call: version 3, expected 3", 3));
        assert!(!is_version_refusal_of("decoded to nothing", 3));
    }
}

/// An older decoder's words for a call of a version it doesn't know
/// (atrium-worker's "call: " and atrium-message's version error).
fn is_version_refusal(why: &str) -> bool {
    why.strip_prefix("call: version ").is_some_and(|r| r.ends_with(", expected 1"))
}

/// The answer fits the box and its bytes are its pixels.
pub fn check(p: &Picture, max_width: u32, max_height: u32) -> Result<(), Error> {
    sized(max_width, max_height)?;
    if p.width == 0 || p.height == 0 || p.width > max_width || p.height > max_height {
        return Err(Error::Answer(format!("{}x{} does not fit 1..={max_width}x{max_height}", p.width, p.height)));
    }
    let want = checked_rgba_len(p.width, p.height)
        .ok_or_else(|| Error::Answer(format!("{}x{} exceeds RGBA buffer bounds", p.width, p.height)))?;
    if p.rgba.len() != want {
        return Err(Error::Answer(format!("{} bytes for {}x{}, not {want}", p.rgba.len(), p.width, p.height)));
    }
    Ok(())
}

/// A natural size is 1..=[`MAX_NATURAL_SIDE`] on each side.
pub fn check_natural((w, h): (u32, u32)) -> Result<(), Error> {
    let ok = |n: u32| (1..=MAX_NATURAL_SIDE).contains(&n);
    if !ok(w) || !ok(h) {
        return Err(Error::Answer(format!("natural size {w}x{h} out of range")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sized_pair_is_its_own_version() {
        let plain = Decode { max_width: 64, max_height: 48 }.to_frame();
        let sized = DecodeSized { max_width: 64, max_height: 48 }.to_frame();
        // The frames differ only in their version, so an older decoder
        // refuses the new call by name, and a v1 caller is answered as before.
        assert_eq!(plain[1..], sized[1..]);
        assert!(Decode::from_frame(&sized, 64).is_err());
        assert!(DecodeSized::from_frame(&plain, 64).is_err());
        let a = PictureSized { width: 2, height: 1, rgba: vec![0; 8], natural_width: 200, natural_height: 100 };
        assert!(Picture::from_frame(&a.to_frame(), 1 << 10).is_err());
        let (p, n) = a.split();
        assert_eq!((p.width, p.height, n), (2, 1, (200, 100)));
        assert!(check_natural((0, 1)).is_err());
        assert!(check_natural((MAX_NATURAL_SIDE + 1, 1)).is_err());
        assert!(check_natural((MAX_NATURAL_SIDE, 1)).is_ok());
    }

    #[test]
    fn an_older_decoder_refusal_is_known() {
        let words = format!("call: {}", atrium_message::Error::Version { got: 2, want: 1 });
        assert!(is_version_refusal(&words));
        assert!(!is_version_refusal("call: version 3, expected 2"));
        assert!(!is_version_refusal("not a picture"));
    }

    #[test]
    fn names() {
        for ok in ["app.svg", "icons/app.svg", "a_b-c.PNG"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", "../x.png", "a/../b", "/abs.png", "a//b", "a b.png", "./x", "x\0.png"] {
            assert!(!valid_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn answers_are_checked() {
        let p = Picture { width: 2, height: 1, rgba: vec![0; 8] };
        assert!(check(&p, 2, 2).is_ok());
        assert!(check(&p, 1, 2).is_err());
        assert!(check(&Picture { rgba: vec![0; 7], ..p.clone() }, 2, 2).is_err());
        assert!(matches!(decode(File::open("/dev/null").unwrap(), 0, 5), Err(Error::Size(0, 5))));
        assert!(matches!(image("../etc/passwd", 5, 5), Err(Error::Name(_))));
    }

    #[test]
    fn messages_round_trip() {
        let d = Decode { max_width: 64, max_height: 48 };
        assert_eq!(Decode::from_frame(&d.to_frame(), 1 << 10).unwrap(), d);
        assert!(Decode::from_frame(&Decode { max_width: 0, max_height: 1 }.to_frame(), 1 << 10).is_err());
    }
}

#[cfg(test)]
mod w20_tests {
    use super::*;

    #[test]
    fn zero_dimensions_and_overflow_are_rejected() {
        assert!(check(&Picture { width: 2, height: 1, rgba: vec![0; 8] }, 2, 2).is_ok());
        assert!(check(&Picture { width: 0, height: 0, rgba: vec![] }, 2, 2).is_err());
        assert!(check(&Picture { width: 1, height: 0, rgba: vec![] }, 2, 2).is_err());
        assert!(check(&Picture { width: 1, height: 1, rgba: vec![0; 4] }, 0, 2).is_err());
        assert!(check(&Picture { width: 1, height: 1, rgba: vec![0; 4] }, MAX_SIDE + 1, 2).is_err());
        assert_eq!(checked_rgba_len(MAX_SIDE, MAX_SIDE), Some(67_108_864));
        assert_eq!(checked_rgba_len(MAX_SIDE + 1, 1), None);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(7)]
    fn verify_valid_name_bytes_rejects_traversal_and_abs() {
        let b: [u8; 4] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= 4);
        let ok = valid_name_bytes(&b[..len]);
        if len == 0 || (len > 0 && b[0] == b'/') {
            assert!(!ok);
        }
        if len >= 2 && b[0] == b'.' && b[1] == b'.' && (len == 2 || b[2] == b'/') {
            assert!(!ok);
        }
        if ok {
            for i in 0..4 {
                if i < len {
                    assert!(b[i] != 0 && b[i] != b'\\');
                }
            }
        }
    }

    #[kani::proof]
    fn verify_checked_rgba_len_bounded_no_overflow() {
        let w: u32 = kani::any();
        let h: u32 = kani::any();
        match checked_rgba_len(w, h) {
            Some(bytes) => {
                assert!(w >= 1 && w <= MAX_SIDE);
                assert!(h >= 1 && h <= MAX_SIDE);
                assert!(bytes >= 4 && bytes <= 67_108_864);
                assert_eq!(bytes % 4, 0);
            }
            None => {
                assert!(!is_valid_decode_box(w, h));
            }
        }
    }

    #[kani::proof]
    fn verify_decode_box_bounds() {
        let w: u32 = kani::any();
        let h: u32 = kani::any();
        assert_eq!(
            is_valid_decode_box(w, h),
            w >= 1 && w <= MAX_SIDE && h >= 1 && h <= MAX_SIDE
        );
    }
}
