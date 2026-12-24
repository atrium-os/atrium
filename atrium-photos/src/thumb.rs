//! Photos' thumbnails on disk: raw pixels with a fixed header, written by
//! Photos from the decoder's checked answer and read back by Photos. No
//! picture format is parsed here (photos.md §2.2): a file is the header
//! and exactly `width × height × 3` bytes, or it is not a thumbnail.
//!
//! ```text
//! "ATPHTHM1"  u32 LE width  u32 LE height  RGB rows, top first
//! ```

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;

use crate::library::{valid_thumb_name, Thumbs};

/// The box a thumbnail is decoded into: a tile of 160 points at 1.5× is
/// 240 pixels. At 3 bytes a pixel a thumbnail is at most 192 KiB.
pub const THUMB_BOX: u32 = 256;
const MAGIC: &[u8; 8] = b"ATPHTHM1";
const HEADER: usize = 16;
/// The most bytes a thumbnail file can be.
pub const MAX_THUMB_FILE: u64 = HEADER as u64 + THUMB_BOX as u64 * THUMB_BOX as u64 * 3;

/// A thumbnail's pixels, as RGBA for drawing.
#[derive(Clone, PartialEq, Eq)]
pub struct Thumb {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl std::fmt::Debug for Thumb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Thumb({}x{})", self.width, self.height)
    }
}

impl Thumb {
    /// `None` unless both sides are `1..=THUMB_BOX` and `rgba` is exactly
    /// their product times 4.
    pub fn new(width: u32, height: u32, rgba: Vec<u8>) -> Option<Thumb> {
        sides_ok(width, height)?;
        (rgba.len() == width as usize * height as usize * 4).then_some(Thumb { width, height, rgba })
    }

    /// The file's bytes.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER + self.rgba.len() / 4 * 3);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        for px in self.rgba.chunks_exact(4) {
            out.extend_from_slice(&px[..3]);
        }
        out
    }

    /// A thumbnail from a file's bytes, or `None` for anything else.
    pub fn decode(b: &[u8]) -> Option<Thumb> {
        if b.len() < HEADER || &b[..8] != MAGIC {
            return None;
        }
        let width = u32::from_le_bytes(b[8..12].try_into().ok()?);
        let height = u32::from_le_bytes(b[12..16].try_into().ok()?);
        let n = sides_ok(width, height)?;
        let body = &b[HEADER..];
        if body.len() != n * 3 {
            return None;
        }
        let mut rgba = Vec::with_capacity(n * 4);
        for px in body.chunks_exact(3) {
            rgba.extend_from_slice(px);
            rgba.push(255);
        }
        Some(Thumb { width, height, rgba })
    }
}

/// The pixel count when both sides are in `1..=THUMB_BOX`.
fn sides_ok(width: u32, height: u32) -> Option<usize> {
    ((1..=THUMB_BOX).contains(&width) && (1..=THUMB_BOX).contains(&height)).then(|| width as usize * height as usize)
}

impl Thumbs {
    /// Read the thumbnail `name`: a name of the thumbnail form only, not
    /// through a link, at most [`MAX_THUMB_FILE`] bytes read.
    pub fn read(&self, name: &str) -> Option<Thumb> {
        if !valid_thumb_name(name) {
            return None;
        }
        let f = fs::OpenOptions::new().read(true).custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32).open(self.dir.join(name)).ok()?;
        let mut b = Vec::new();
        f.take(MAX_THUMB_FILE + 1).read_to_end(&mut b).ok()?;
        Thumb::decode(&b)
    }

    /// Write the thumbnail `name` whole: a fresh file (0600, never through
    /// a link), synced, renamed over any old one.
    pub fn write(&self, name: &str, t: &Thumb) -> std::io::Result<()> {
        if !valid_thumb_name(name) {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a thumbnail's name"));
        }
        fs::create_dir_all(&self.dir)?;
        let tmp = self.dir.join(format!(".{name}.new"));
        let _ = fs::remove_file(&tmp);
        let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(&t.encode())?;
        f.sync_all()?;
        fs::rename(&tmp, self.dir.join(name))
    }

    /// A thumbnail's size on disk (0 when it isn't there).
    pub fn size_of(&self, name: &str) -> u64 {
        if !valid_thumb_name(name) {
            return 0;
        }
        fs::symlink_metadata(self.dir.join(name)).map(|m| m.len()).unwrap_or(0)
    }
}

/// Turn decoded pixels upright by the EXIF orientation (1 to 8; anything
/// else is upright): mirrored left to right for 2, 4, 5 and 7, then turned
/// clockwise by quarters. `rgba` must be `w × h × 4` bytes; the result's
/// size is returned with it.
pub fn upright(w: u32, h: u32, rgba: Vec<u8>, orientation: u8) -> (u32, u32, Vec<u8>) {
    let (mirror, quarters) = match orientation {
        2 => (true, 0),
        3 => (false, 2),
        4 => (true, 2),
        5 => (true, 3),
        6 => (false, 1),
        7 => (true, 1),
        8 => (false, 3),
        _ => (false, 0),
    };
    let (wu, hu) = (w as usize, h as usize);
    if rgba.len() != wu * hu * 4 || (!mirror && quarters == 0) {
        return (w, h, rgba);
    }
    let mut src = rgba;
    if mirror {
        for row in src.chunks_exact_mut(wu * 4) {
            for x in 0..wu / 2 {
                let (a, b) = (x * 4, (wu - 1 - x) * 4);
                for k in 0..4 {
                    row.swap(a + k, b + k);
                }
            }
        }
    }
    if quarters == 0 {
        return (w, h, src);
    }
    let nw = if quarters % 2 == 1 { hu } else { wu };
    let mut out = vec![0u8; src.len()];
    for y in 0..hu {
        for x in 0..wu {
            let (nx, ny) = match quarters {
                1 => (hu - 1 - y, x),
                2 => (wu - 1 - x, hu - 1 - y),
                _ => (y, wu - 1 - x),
            };
            let (s, d) = ((y * wu + x) * 4, (ny * nw + nx) * 4);
            out[d..d + 4].copy_from_slice(&src[s..s + 4]);
        }
    }
    if quarters % 2 == 1 { (h, w, out) } else { (w, h, out) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(w: u32, h: u32) -> Vec<u8> {
        (0..w * h).flat_map(|i| [i as u8, (i >> 8) as u8, 7, 255]).collect()
    }

    #[test]
    fn a_thumbnail_reads_back_and_nothing_else_does() {
        let t = Thumb::new(3, 2, px(3, 2)).unwrap();
        let b = t.encode();
        assert_eq!(b.len(), 16 + 18);
        assert_eq!(Thumb::decode(&b), Some(t.clone()));
        let mut short = b.clone();
        short.pop();
        let mut long = b.clone();
        long.push(0);
        let mut magic = b.clone();
        magic[0] = b'X';
        let mut wide = b.clone();
        wide[8..12].copy_from_slice(&(THUMB_BOX + 1).to_le_bytes());
        let mut zero = b.clone();
        zero[12..16].copy_from_slice(&0u32.to_le_bytes());
        let mut huge = b.clone();
        huge[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        huge[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        for bad in [short, long, magic, wide, zero, huge, Vec::new(), b"\x89PNG\r\n\x1a\n".to_vec()] {
            assert_eq!(Thumb::decode(&bad), None);
        }
        assert!(Thumb::new(THUMB_BOX + 1, 1, px(THUMB_BOX + 1, 1)).is_none());
        assert!(Thumb::new(2, 2, px(2, 1)).is_none());
    }

    #[test]
    fn thumbnails_are_written_whole_and_read_by_their_names_only() {
        let d = tempfile::tempdir().unwrap();
        let th = Thumbs { dir: d.path().join("thumbs") };
        let t = Thumb::new(2, 2, px(2, 2)).unwrap();
        th.write("1-2-3.thumb", &t).unwrap();
        assert_eq!(th.read("1-2-3.thumb"), Some(t.clone()));
        assert_eq!(th.size_of("1-2-3.thumb"), 16 + 12);
        assert!(th.write("../index", &t).is_err());
        assert_eq!(th.read("index"), None);
        std::fs::write(d.path().join("other"), t.encode()).unwrap();
        std::os::unix::fs::symlink(d.path().join("other"), th.dir.join("4-5-6.thumb")).unwrap();
        assert_eq!(th.read("4-5-6.thumb"), None, "never through a link");
        assert_eq!(th.size_of("4-5-6.thumb"), std::fs::symlink_metadata(th.dir.join("4-5-6.thumb")).unwrap().len());
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(th.dir.join("1-2-3.thumb")).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn orientation_turns_and_mirrors_as_exif_says() {
        // 2 × 1: a then b.
        let (a, b) = ([1, 0, 0, 255], [2, 0, 0, 255]);
        let two: Vec<u8> = [a, b].concat();
        assert_eq!(upright(2, 1, two.clone(), 1), (2, 1, two.clone()));
        assert_eq!(upright(2, 1, two.clone(), 9), (2, 1, two.clone()));
        assert_eq!(upright(2, 1, two.clone(), 2), (2, 1, [b, a].concat()));
        assert_eq!(upright(2, 1, two.clone(), 3), (2, 1, [b, a].concat()));
        assert_eq!(upright(2, 1, two.clone(), 4), (2, 1, two.clone()));
        // A quarter clockwise: a on top.
        assert_eq!(upright(2, 1, two.clone(), 6), (1, 2, [a, b].concat()));
        assert_eq!(upright(2, 1, two.clone(), 8), (1, 2, [b, a].concat()));
        // Transpose (5) puts a on top; transverse (7) puts b on top.
        assert_eq!(upright(2, 1, two.clone(), 5), (1, 2, [a, b].concat()));
        assert_eq!(upright(2, 1, two.clone(), 7), (1, 2, [b, a].concat()));
    }
}
