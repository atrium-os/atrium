//! What a JPEG's EXIF says of the picture (photos.md §3): when it was
//! taken and how it is turned. Read only here, in the decoder's jail.
//!
//! Bounded: segments are walked only up to the first scan, at most
//! [`MAX_SEGMENTS`] of them; one APP1 `Exif` block of at most 64 KiB is
//! read; each directory has at most [`MAX_ENTRIES`] entries; the EXIF
//! directory is followed once; every offset is checked against the block.
//! Anything malformed is no fact, never an error: the picture still
//! decodes.

/// Segments looked at before the first scan.
pub const MAX_SEGMENTS: usize = 64;
/// Entries read per directory.
pub const MAX_ENTRIES: usize = 512;

const ORIENTATION: u16 = 0x0112;
const EXIF_IFD: u16 = 0x8769;
const DATE_TIME_ORIGINAL: u16 = 0x9003;
const DATE_TIME: u16 = 0x0132;

/// The facts found, each `None` when absent or malformed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Facts {
    /// `YYYY:MM:DD HH:MM:SS`, checked by [`atrium_assets::is_exif_time`].
    pub taken: Option<String>,
    /// 1 to 8.
    pub orientation: Option<u8>,
    /// Whether `taken` is DateTimeOriginal (`false`: DateTime, which is
    /// when the file was last changed).
    pub original: bool,
}

/// The facts in `bytes`, if it is a JPEG with an EXIF block.
pub fn facts(bytes: &[u8]) -> Facts {
    exif_block(bytes).map(tiff).unwrap_or_default()
}

/// The TIFF data of the first APP1 `Exif\0\0` segment.
fn exif_block(b: &[u8]) -> Option<&[u8]> {
    if b.get(..2)? != [0xff, 0xd8] {
        return None;
    }
    let mut i = 2usize;
    for _ in 0..MAX_SEGMENTS {
        if *b.get(i)? != 0xff {
            return None;
        }
        let marker = *b.get(i + 1)?;
        // Fill bytes and standalone markers carry no length.
        if marker == 0xff {
            i += 1;
            continue;
        }
        if marker == 0xd8 || (0xd0..=0xd7).contains(&marker) || marker == 0x01 {
            i += 2;
            continue;
        }
        if marker == 0xda || marker == 0xd9 {
            return None;
        }
        let len = usize::from(u16::from_be_bytes([*b.get(i + 2)?, *b.get(i + 3)?]));
        if len < 2 {
            return None;
        }
        let body = b.get(i + 4..i + 2 + len)?;
        if marker == 0xe1 && body.starts_with(b"Exif\0\0") {
            return Some(&body[6..]);
        }
        i += 2 + len;
    }
    None
}

#[derive(Clone, Copy)]
struct Tiff<'a> {
    b: &'a [u8],
    le: bool,
}

impl<'a> Tiff<'a> {
    fn u16(&self, at: usize) -> Option<u16> {
        let s: [u8; 2] = self.b.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(if self.le { u16::from_le_bytes(s) } else { u16::from_be_bytes(s) })
    }
    fn u32(&self, at: usize) -> Option<u32> {
        let s: [u8; 4] = self.b.get(at..at.checked_add(4)?)?.try_into().ok()?;
        Some(if self.le { u32::from_le_bytes(s) } else { u32::from_be_bytes(s) })
    }
    /// The directory at `off`: each (tag, type, count, value/offset field at).
    fn entries(&self, off: usize) -> impl Iterator<Item = (u16, u16, u32, usize)> + '_ {
        let n = self.u16(off).map_or(0, usize::from).min(MAX_ENTRIES);
        (0..n).filter_map(move |k| {
            let e = off.checked_add(2)?.checked_add(k.checked_mul(12)?)?;
            Some((self.u16(e)?, self.u16(e + 2)?, self.u32(e + 4)?, e + 8))
        })
    }
    /// An ASCII value of exactly 19 characters and a NUL, as EXIF's times are.
    fn time(&self, ty: u16, count: u32, field: usize) -> Option<String> {
        if ty != 2 || count != 20 {
            return None;
        }
        let at = usize::try_from(self.u32(field)?).ok()?;
        let v = self.b.get(at..at.checked_add(19)?)?;
        let t = std::str::from_utf8(v).ok()?;
        atrium_assets::is_exif_time(t).then(|| t.to_string())
    }
}

fn tiff(b: &[u8]) -> Facts {
    let le = match b.get(..4) {
        Some([b'I', b'I', 42, 0]) => true,
        Some([b'M', b'M', 0, 42]) => false,
        _ => return Facts::default(),
    };
    let t = Tiff { b, le };
    let Some(ifd0) = t.u32(4).and_then(|o| usize::try_from(o).ok()) else { return Facts::default() };
    let mut f = Facts::default();
    let mut exif_at = None;
    let mut fallback = None;
    let (mut seen_orientation, mut seen_exif, mut seen_time) = (false, false, false);
    for (tag, ty, count, field) in t.entries(ifd0) {
        match tag {
            // The first of each tag wins, so every reader of the file sees
            // the same picture.
            ORIENTATION if ty == 3 && count == 1 && !seen_orientation => {
                seen_orientation = true;
                f.orientation = t.u16(field).and_then(|v| u8::try_from(v).ok()).filter(|v| (1..=8).contains(v));
            }
            EXIF_IFD if (ty == 4 || ty == 13) && count == 1 && !seen_exif => {
                seen_exif = true;
                exif_at = t.u32(field).and_then(|o| usize::try_from(o).ok()).filter(|&o| o != ifd0);
            }
            DATE_TIME if !seen_time => {
                seen_time = true;
                fallback = t.time(ty, count, field);
            }
            _ => {}
        }
    }
    if let Some(at) = exif_at {
        f.taken = t.entries(at).find(|e| e.0 == DATE_TIME_ORIGINAL).and_then(|(_, ty, count, field)| t.time(ty, count, field));
    }
    f.original = f.taken.is_some();
    if f.taken.is_none() {
        f.taken = fallback;
    }
    f
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A JPEG start, one APP1 Exif segment holding `tiff`, then a scan.
    fn jpeg(tiff: &[u8]) -> Vec<u8> {
        let mut v = vec![0xff, 0xd8, 0xff, 0xe0, 0, 4, 0, 0]; // an APP0 first
        let len = (2 + 6 + tiff.len()) as u16;
        v.extend_from_slice(&[0xff, 0xe1]);
        v.extend_from_slice(&len.to_be_bytes());
        v.extend_from_slice(b"Exif\0\0");
        v.extend_from_slice(tiff);
        v.extend_from_slice(&[0xff, 0xda, 0, 2, 0xff, 0xd9]);
        v
    }

    /// A TIFF block: IFD0 with orientation and an EXIF pointer, and an EXIF
    /// directory with DateTimeOriginal.
    fn tiff(le: bool, orientation: u16, taken: &[u8; 19]) -> Vec<u8> {
        let p16 = |v: u16| if le { v.to_le_bytes() } else { v.to_be_bytes() };
        let p32 = |v: u32| if le { v.to_le_bytes() } else { v.to_be_bytes() };
        let mut t = Vec::new();
        t.extend_from_slice(if le { b"II" } else { b"MM" });
        t.extend_from_slice(&p16(42));
        t.extend_from_slice(&p32(8));
        // IFD0 at 8: two entries, then next = 0.
        t.extend_from_slice(&p16(2));
        t.extend_from_slice(&p16(ORIENTATION)); t.extend_from_slice(&p16(3)); t.extend_from_slice(&p32(1));
        t.extend_from_slice(&p16(orientation)); t.extend_from_slice(&[0, 0]);
        let exif_at = 8 + 2 + 24 + 4;
        t.extend_from_slice(&p16(EXIF_IFD)); t.extend_from_slice(&p16(4)); t.extend_from_slice(&p32(1)); t.extend_from_slice(&p32(exif_at));
        t.extend_from_slice(&p32(0));
        // EXIF directory: one entry, the time after it.
        let time_at = exif_at + 2 + 12 + 4;
        t.extend_from_slice(&p16(1));
        t.extend_from_slice(&p16(DATE_TIME_ORIGINAL)); t.extend_from_slice(&p16(2)); t.extend_from_slice(&p32(20)); t.extend_from_slice(&p32(time_at));
        t.extend_from_slice(&p32(0));
        t.extend_from_slice(taken);
        t.push(0);
        t
    }

    #[test]
    fn the_date_taken_and_the_turn_are_read_in_either_byte_order() {
        for le in [true, false] {
            let f = facts(&jpeg(&tiff(le, 6, b"2024:07:14 18:03:59")));
            assert_eq!(f, Facts { taken: Some("2024:07:14 18:03:59".into()), orientation: Some(6), original: true }, "le={le}");
        }
    }

    #[test]
    fn what_is_malformed_is_no_fact() {
        assert_eq!(facts(&jpeg(&tiff(true, 9, b"2024:07:14 18:03:59"))).orientation, None, "orientation 9");
        assert_eq!(facts(&jpeg(&tiff(true, 1, b"2024:13:14 18:03:59"))).taken, None, "month 13");
        assert_eq!(facts(&jpeg(&tiff(true, 1, b"2024:07:14 18:03:5\x01"))).taken, None, "a control");
        assert_eq!(facts(b"\x89PNG\r\n\x1a\n"), Facts::default(), "not a JPEG");
        assert_eq!(facts(&[0xff, 0xd8, 0xff, 0xe1, 0xff, 0xff]), Facts::default(), "a length past the end");
        assert_eq!(facts(&[0xff, 0xd8, 0xff, 0xe1, 0, 1]), Facts::default(), "a length under 2");
    }

    #[test]
    fn offsets_out_of_the_block_and_loops_are_bounded() {
        let mut t = tiff(true, 3, b"2024:07:14 18:03:59");
        // The EXIF pointer at IFD0's start (a loop): refused, and only
        // IFD0's facts are kept.
        let ptr = 8 + 2 + 12 + 8;
        t[ptr..ptr + 4].copy_from_slice(&8u32.to_le_bytes());
        assert_eq!(facts(&jpeg(&t)), Facts { taken: None, orientation: Some(3), original: false });
        // A time offset far past the block.
        let mut t = tiff(true, 3, b"2024:07:14 18:03:59");
        let time_field = 8 + 2 + 24 + 4 + 2 + 8;
        t[time_field..time_field + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(facts(&jpeg(&t)).taken, None);
        // A directory claiming 65535 entries reads at most MAX_ENTRIES and
        // stops at the block's end.
        let mut t = tiff(true, 3, b"2024:07:14 18:03:59");
        t[8..10].copy_from_slice(&u16::MAX.to_le_bytes());
        let _ = facts(&jpeg(&t));
    }

    /// Every byte of a good block changed, and every cut of it: no panic,
    /// and any time found is still a checked one (a stand-in for the
    /// fuzz target, which runs the same body on random input).
    #[test]
    fn changed_and_cut_blocks_never_panic() {
        let good = jpeg(&tiff(false, 8, b"2001:02:03 04:05:06"));
        for i in 0..good.len() {
            for v in [0u8, 1, 0x7f, 0xff, good[i] ^ 0x80] {
                let mut b = good.clone();
                b[i] = v;
                let f = facts(&b);
                assert!(f.taken.as_deref().is_none_or(atrium_assets::is_exif_time));
                assert!(f.orientation.is_none_or(|o| (1..=8).contains(&o)));
            }
            let _ = facts(&good[..i]);
        }
    }

    #[test]
    fn the_first_orientation_wins() {
        let mut t = tiff(true, 6, b"2024:07:14 18:03:59");
        // Make the EXIF pointer entry a second Orientation of 3.
        let e = 8 + 2 + 12;
        t[e..e + 2].copy_from_slice(&ORIENTATION.to_le_bytes());
        t[e + 2..e + 4].copy_from_slice(&3u16.to_le_bytes());
        t[e + 8..e + 10].copy_from_slice(&3u16.to_le_bytes());
        assert_eq!(facts(&jpeg(&t)).orientation, Some(6));
    }

    #[test]
    fn many_segments_before_exif_stop_the_walk() {
        let mut v = vec![0xff, 0xd8];
        for _ in 0..MAX_SEGMENTS {
            v.extend_from_slice(&[0xff, 0xe2, 0, 2]);
        }
        let rest = jpeg(&tiff(true, 6, b"2024:07:14 18:03:59"));
        v.extend_from_slice(&rest[2..]);
        assert_eq!(facts(&v), Facts::default());
    }
}
