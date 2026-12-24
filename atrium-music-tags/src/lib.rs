//! Song tags (docs/spec/music.md §4): ID3v2.3/2.4 and v1, FLAC metadata
//! (Vorbis comments, PICTURE), and Ogg Vorbis/Opus comment headers.
//!
//! Safe Rust, no I/O: it reads a byte slice (the head of a file, and its
//! last 128 bytes for ID3v1). Every length is checked against what is left
//! before anything is allocated; compressed and encrypted ID3 frames are
//! skipped, never inflated; counts are capped (MU-M3). What is malformed is
//! left out, never an error: a song with bad tags still plays.
#![forbid(unsafe_code)]

/// The longest tag value kept, in bytes (cut on a character boundary).
pub const MAX_VALUE: usize = 1024;
/// The most comments or frames read from one block.
pub const MAX_ITEMS: usize = 512;
/// The most Vorbis comments kept.
pub const MAX_COMMENTS: usize = 64;
/// The largest cover kept, in bytes (it goes to the image decoder).
pub const MAX_COVER: usize = 16 << 20;
/// The most of a file the tags are looked for in.
pub const MAX_HEAD: usize = MAX_COVER + (1 << 20);

/// What a song's tags say. Every string is checked UTF-8, controls removed,
/// at most [`MAX_VALUE`] bytes.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Tags {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub track: Option<u32>,
    pub disc: Option<u32>,
    pub year: Option<u32>,
    /// The front cover's bytes (or the first picture), still encoded.
    pub cover: Option<Vec<u8>>,
}

impl Tags {
    fn set(&mut self, key: &str, value: &str) {
        let v = clean(value);
        if v.is_empty() {
            return;
        }
        let slot = match key {
            "title" => &mut self.title,
            "artist" => &mut self.artist,
            "album" => &mut self.album,
            "album_artist" => &mut self.album_artist,
            "track" => { self.track = self.track.or(number(&v)); return }
            "disc" => { self.disc = self.disc.or(number(&v)); return }
            "year" => { self.year = self.year.or(year(&v)); return }
            _ => return,
        };
        // The first of each wins, as for EXIF (one reader, one answer).
        if slot.is_none() {
            *slot = Some(v);
        }
    }
}

/// The tags of the song whose first bytes are `head` and whose last 128
/// bytes (for ID3v1) are `tail`.
pub fn read(head: &[u8], tail: &[u8]) -> Tags {
    let head = &head[..head.len().min(MAX_HEAD)];
    let mut t = Tags::default();
    let mut rest = head;
    if let Some(after) = id3v2(head, &mut t) {
        rest = after;
    }
    if rest.starts_with(b"fLaC") {
        flac(&rest[4..], &mut t);
    } else if rest.starts_with(b"OggS") {
        ogg(rest, &mut t);
    }
    id3v1(tail, &mut t);
    t
}

/// The shared rule (atrium-shown), cut to [`MAX_VALUE`] bytes.
fn clean(s: &str) -> String {
    atrium_shown::shown_within(s, MAX_VALUE).trim().to_string()
}

/// "3" or "3/12": the 3, if it is 1 to 9999.
fn number(s: &str) -> Option<u32> {
    let n = s.split('/').next()?.trim();
    (n.len() <= 4).then(|| n.parse().ok()).flatten().filter(|n| (1..=9999).contains(n))
}

/// The year at the start of "2024", "2024-07-14" and the like.
fn year(s: &str) -> Option<u32> {
    let y: u32 = s.get(..4)?.parse().ok()?;
    (1000..=9999).contains(&y).then_some(y)
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at.checked_add(4)?)?.try_into().ok()?))
}
fn le32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at.checked_add(4)?)?.try_into().ok()?))
}
fn synchsafe(b: &[u8]) -> Option<usize> {
    if b.len() != 4 || b.iter().any(|x| x & 0x80 != 0) {
        return None;
    }
    let u = |i: usize| usize::from(b[i]);
    Some((u(0) << 21) | (u(1) << 14) | (u(2) << 7) | u(3))
}

/// An ID3v2 tag at the start: read it, and return what follows it.
fn id3v2<'a>(b: &'a [u8], t: &mut Tags) -> Option<&'a [u8]> {
    if b.get(..3)? != b"ID3" {
        return None;
    }
    let (major, flags) = (*b.get(3)?, *b.get(5)?);
    let size = synchsafe(b.get(6..10)?)?;
    let end = 10usize.checked_add(size)?;
    let after = b.get(end..).unwrap_or(&[]);
    if !(3..=4).contains(&major) {
        return Some(after);
    }
    let Some(body) = b.get(10..end.min(b.len())) else { return Some(after) };
    // A whole-tag unsynchronisation (v2.3) is undone on a copy of the tag.
    let owned;
    let mut body: &[u8] = if flags & 0x80 != 0 && major == 3 { owned = unsync(body); &owned } else { body };
    if flags & 0x40 != 0 {
        // An extended header: skipped by its size.
        let n = if major == 4 { body.get(..4).and_then(synchsafe) } else { be32(body, 0).and_then(|v| usize::try_from(v).ok()).and_then(|v| v.checked_add(4)) };
        let Some(rest) = n.and_then(|n| body.get(n..)) else { return Some(after) };
        body = rest;
    }
    let mut at = 0usize;
    for _ in 0..MAX_ITEMS {
        let Some(h) = body.get(at..at + 10) else { break };
        if h[0] == 0 {
            break; // padding
        }
        let Ok(id) = std::str::from_utf8(&h[..4]) else { break };
        let len = if major == 4 { synchsafe(&h[4..8]) } else { be32(h, 4).and_then(|v| usize::try_from(v).ok()) };
        let Some(len) = len else { break };
        let fflags = u16::from_be_bytes([h[8], h[9]]);
        let start = at + 10;
        let Some(stop) = start.checked_add(len) else { break };
        let Some(data) = body.get(start..stop) else { break };
        at = stop;
        // v2.4: compressed 0x0008, encrypted 0x0004, unsynchronised 0x0002,
        // data length 0x0001; v2.3: compressed 0x0080, encrypted 0x0040.
        let (compressed, encrypted) = if major == 4 { (fflags & 0x0008 != 0, fflags & 0x0004 != 0) } else { (fflags & 0x0080 != 0, fflags & 0x0040 != 0) };
        if compressed || encrypted {
            continue;
        }
        let frame_owned;
        let mut data = data;
        if major == 4 && fflags & 0x0001 != 0 {
            data = data.get(4..).unwrap_or(&[]);
        }
        if major == 4 && fflags & 0x0002 != 0 {
            frame_owned = unsync(data);
            data = &frame_owned;
        }
        let key = match id {
            "TIT2" => "title", "TPE1" => "artist", "TALB" => "album", "TPE2" => "album_artist",
            "TRCK" => "track", "TPOS" => "disc", "TYER" | "TDRC" => "year",
            "APIC" => { if t.cover.is_none() { t.cover = apic(data) } continue }
            _ => continue,
        };
        if let Some(v) = id3_text(data) {
            t.set(key, &v);
        }
    }
    Some(after)
}

/// Undo unsynchronisation: every `FF 00` becomes `FF`.
fn unsync(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        out.push(b[i]);
        if b[i] == 0xff && b.get(i + 1) == Some(&0) {
            i += 1;
        }
        i += 1;
    }
    out
}

/// A text frame: an encoding byte, then the text (the first of several).
fn id3_text(d: &[u8]) -> Option<String> {
    let (&enc, s) = d.split_first()?;
    let s = match enc {
        0 => s.iter().take_while(|&&c| c != 0).map(|&c| char::from(c)).collect(),
        3 => String::from_utf8(s.split(|&c| c == 0).next()?.to_vec()).ok()?,
        1 | 2 => utf16(s, enc == 2)?,
        _ => return None,
    };
    Some(s)
}

/// UTF-16, with a BOM (encoding 1) or big-endian (2), to the first NUL.
fn utf16(s: &[u8], be_default: bool) -> Option<String> {
    let (mut be, mut s) = (be_default, s);
    match s.get(..2) {
        Some([0xfe, 0xff]) => { be = true; s = &s[2..] }
        Some([0xff, 0xfe]) => { be = false; s = &s[2..] }
        _ if !be_default => return None, // encoding 1 needs its BOM
        _ => {}
    }
    let units: Vec<u16> = s.chunks_exact(2).map(|c| if be { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_le_bytes([c[0], c[1]]) })
        .take_while(|&u| u != 0).collect();
    char::decode_utf16(units).collect::<Result<String, _>>().ok()
}

/// An APIC frame's picture bytes.
fn apic(d: &[u8]) -> Option<Vec<u8>> {
    let (&enc, rest) = d.split_first()?;
    let mime_end = rest.iter().position(|&c| c == 0)?;
    let rest = rest.get(mime_end + 1..)?;
    let rest = rest.get(1..)?; // picture type
    // The description, NUL-terminated in its encoding.
    let pic = if enc == 1 || enc == 2 {
        let mut i = 0;
        loop {
            let pair = rest.get(i..i + 2)?;
            i += 2;
            if pair == [0, 0] { break rest.get(i..)? }
        }
    } else {
        rest.get(rest.iter().position(|&c| c == 0)? + 1..)?
    };
    (!pic.is_empty() && pic.len() <= MAX_COVER).then(|| pic.to_vec())
}

/// ID3v1 in the last 128 bytes: only what the rest didn't say.
fn id3v1(tail: &[u8], t: &mut Tags) {
    let Some(b) = tail.len().checked_sub(128).and_then(|s| tail.get(s..)) else { return };
    if &b[..3] != b"TAG" {
        return;
    }
    let field = |r: std::ops::Range<usize>| -> String { b[r].iter().take_while(|&&c| c != 0).map(|&c| char::from(c)).collect() };
    t.set("title", &field(3..33));
    t.set("artist", &field(33..63));
    t.set("album", &field(63..93));
    t.set("year", &field(93..97));
    if b[125] == 0 && b[126] != 0 {
        t.set("track", &b[126].to_string());
    }
}

/// FLAC metadata blocks, after "fLaC".
fn flac(mut b: &[u8], t: &mut Tags) {
    for _ in 0..MAX_ITEMS {
        let Some(h) = b.get(..4) else { return };
        let (last, kind) = (h[0] & 0x80 != 0, h[0] & 0x7f);
        let len = usize::from(h[1]) << 16 | usize::from(h[2]) << 8 | usize::from(h[3]);
        let Some(body) = b.get(4..4 + len) else { return };
        match kind {
            4 => vorbis_comments(body, t),
            6 if t.cover.is_none() => t.cover = flac_picture(body),
            _ => {}
        }
        if last {
            return;
        }
        b = &b[4 + len..];
    }
}

/// A Vorbis comment block: vendor, count, then `KEY=value` items (lengths LE).
fn vorbis_comments(b: &[u8], t: &mut Tags) {
    let Some(vlen) = le32(b, 0).and_then(|v| usize::try_from(v).ok()) else { return };
    let Some(mut at) = vlen.checked_add(4) else { return };
    let Some(n) = le32(b, at) else { return };
    at += 4;
    for _ in 0..usize::try_from(n).unwrap_or(usize::MAX).min(MAX_COMMENTS) {
        let Some(len) = le32(b, at).and_then(|v| usize::try_from(v).ok()) else { return };
        let Some(item) = at.checked_add(4).and_then(|s| b.get(s..s.checked_add(len)?)) else { return };
        let Some(next) = at.checked_add(4).and_then(|a| a.checked_add(len)) else { return };
        at = next;
        let Ok(s) = std::str::from_utf8(item) else { continue };
        let Some((k, v)) = s.split_once('=') else { continue };
        let key = match k.to_ascii_uppercase().as_str() {
            "TITLE" => "title", "ARTIST" => "artist", "ALBUM" => "album", "ALBUMARTIST" | "ALBUM ARTIST" => "album_artist",
            "TRACKNUMBER" => "track", "DISCNUMBER" => "disc", "DATE" | "YEAR" => "year",
            _ => continue,
        };
        t.set(key, v);
    }
}

/// A FLAC PICTURE block's bytes (every length checked before use).
fn flac_picture(b: &[u8]) -> Option<Vec<u8>> {
    let mut at = 4usize; // picture type
    let mime = usize::try_from(be32(b, at)?).ok()?;
    at = at.checked_add(4)?.checked_add(mime)?;
    let desc = usize::try_from(be32(b, at)?).ok()?;
    at = at.checked_add(4)?.checked_add(desc)?.checked_add(16)?; // width, height, depth, colours
    let len = usize::try_from(be32(b, at)?).ok()?;
    at = at.checked_add(4)?;
    if len == 0 || len > MAX_COVER {
        return None;
    }
    Some(b.get(at..at.checked_add(len)?)?.to_vec())
}

/// The comment header of an Ogg Vorbis or Opus stream: the second packet,
/// gathered from the first pages (at most [`MAX_ITEMS`] pages, packet at
/// most 1 MiB).
fn ogg(b: &[u8], t: &mut Tags) {
    let mut packets: Vec<Vec<u8>> = vec![Vec::new()];
    let mut at = 0usize;
    let mut serial = None;
    for _ in 0..MAX_ITEMS {
        let Some(h) = b.get(at..at + 27) else { return };
        if &h[..4] != b"OggS" {
            return;
        }
        let nseg = usize::from(h[26]);
        let Some(lacing) = b.get(at + 27..at + 27 + nseg) else { return };
        let mut data = at + 27 + nseg;
        // Only the first stream's pages: another stream of a multiplexed
        // file is skipped by its length.
        let this = le32(h, 14);
        if *serial.get_or_insert(this) != this {
            at = data + lacing.iter().map(|&l| usize::from(l)).sum::<usize>();
            continue;
        }
        for &l in lacing {
            let Some(seg) = b.get(data..data + usize::from(l)) else { return };
            data += usize::from(l);
            let Some(cur) = packets.last_mut() else { return };
            if cur.len() + seg.len() > 1 << 20 {
                return;
            }
            cur.extend_from_slice(seg);
            if l < 255 {
                if packets.len() == 2 {
                    let p = &packets[1];
                    if let Some(c) = p.strip_prefix(b"\x03vorbis").or_else(|| p.strip_prefix(b"OpusTags")) {
                        vorbis_comments(c, t);
                    }
                    return;
                }
                packets.push(Vec::new());
            }
        }
        at = data;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ss(n: usize) -> [u8; 4] {
        [(n >> 21) as u8 & 0x7f, (n >> 14) as u8 & 0x7f, (n >> 7) as u8 & 0x7f, n as u8 & 0x7f]
    }

    fn frame4(id: &[u8; 4], data: &[u8], flags: u16) -> Vec<u8> {
        let mut v = id.to_vec();
        v.extend_from_slice(&ss(data.len()));
        v.extend_from_slice(&flags.to_be_bytes());
        v.extend_from_slice(data);
        v
    }

    fn id3v24(frames: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = frames.concat();
        let mut v = b"ID3\x04\x00\x00".to_vec();
        v.extend_from_slice(&ss(body.len() + 8));
        v.extend_from_slice(&body);
        v.extend_from_slice(&[0; 8]); // padding
        v
    }

    #[test]
    fn id3v24_text_utf16_and_a_cover() {
        let mut utf16 = vec![1u8, 0xff, 0xfe];
        for u in "Ärtist".encode_utf16() { utf16.extend_from_slice(&u.to_le_bytes()); }
        let mut apic = b"\x00image/png\x00\x03desc\x00".to_vec();
        apic.extend_from_slice(b"\x89PNG....");
        let tag = id3v24(&[
            frame4(b"TIT2", b"\x03Song\x00", 0),
            frame4(b"TPE1", &utf16, 0),
            frame4(b"TRCK", b"\x003/12", 0),
            frame4(b"TDRC", b"\x032024-07-14", 0),
            frame4(b"TALB", b"\x03Hidden", 0x0008), // compressed: skipped
            frame4(b"APIC", &apic, 0),
        ]);
        let mut song = tag.clone();
        song.extend_from_slice(b"\xff\xfbMP3 frames");
        let t = read(&song, &[]);
        assert_eq!(t.title.as_deref(), Some("Song"));
        assert_eq!(t.artist.as_deref(), Some("Ärtist"));
        assert_eq!((t.track, t.year, t.album.as_deref()), (Some(3), Some(2024), None));
        assert_eq!(t.cover.as_deref(), Some(&b"\x89PNG...."[..]));
    }

    #[test]
    fn bad_sizes_and_encodings_are_left_out() {
        // A size byte with the top bit set is not synchsafe: no tag.
        assert_eq!(read(b"ID3\x04\x00\x00\x80\x00\x00\x00", &[]), Tags::default());
        // A frame longer than the tag: stops there.
        let mut v = b"ID3\x04\x00\x00".to_vec();
        v.extend_from_slice(&ss(20));
        v.extend_from_slice(b"TIT2");
        v.extend_from_slice(&ss(1000));
        v.extend_from_slice(&[0, 0, 3]);
        assert_eq!(read(&v, &[]).title, None);
        // UTF-16 without a BOM (encoding 1), and an odd length.
        let t = read(&id3v24(&[frame4(b"TIT2", b"\x01S\x00o\x00", 0)]), &[]);
        assert_eq!(t.title, None);
        // A control and a bidi override are removed; long values cut.
        let long = format!("\x03A\u{202e}B\x07C{}", "x".repeat(5000));
        let t = read(&id3v24(&[frame4(b"TIT2", long.as_bytes(), 0)]), &[]);
        let title = t.title.unwrap();
        assert!(title.starts_with("ABC") && title.len() == MAX_VALUE);
    }

    #[test]
    fn unsynchronised_frames_are_undone_within_the_frame() {
        let t = read(&id3v24(&[frame4(b"TIT2", b"\x00a\xff\x00b", 0x0002)]), &[]);
        assert_eq!(t.title.as_deref(), Some("a\u{ff}b"));
    }

    fn le(n: usize) -> [u8; 4] { (n as u32).to_le_bytes() }

    fn comments(items: &[&str]) -> Vec<u8> {
        let mut v = le(3).to_vec();
        v.extend_from_slice(b"ven");
        v.extend_from_slice(&le(items.len()));
        for i in items { v.extend_from_slice(&le(i.len())); v.extend_from_slice(i.as_bytes()); }
        v
    }

    #[test]
    fn flac_comments_and_picture() {
        let c = comments(&["TITLE=Fl", "artist=Ar", "TRACKNUMBER=7", "DATE=1999"]);
        let mut pic = 3u32.to_be_bytes().to_vec();
        pic.extend_from_slice(&9u32.to_be_bytes()); pic.extend_from_slice(b"image/png");
        pic.extend_from_slice(&0u32.to_be_bytes());
        pic.extend_from_slice(&[0; 16]);
        pic.extend_from_slice(&4u32.to_be_bytes()); pic.extend_from_slice(b"PICT");
        let mut f = b"fLaC".to_vec();
        f.extend_from_slice(&[0, 0, 0, 34]); f.extend_from_slice(&[0; 34]); // STREAMINFO
        f.push(4); f.extend_from_slice(&(c.len() as u32).to_be_bytes()[1..]); f.extend_from_slice(&c);
        f.push(0x80 | 6); f.extend_from_slice(&(pic.len() as u32).to_be_bytes()[1..]); f.extend_from_slice(&pic);
        let t = read(&f, &[]);
        assert_eq!((t.title.as_deref(), t.artist.as_deref(), t.track, t.year), (Some("Fl"), Some("Ar"), Some(7), Some(1999)));
        assert_eq!(t.cover.as_deref(), Some(&b"PICT"[..]));
        // A PICTURE whose length runs past the block: no cover.
        let mut bad = pic.clone();
        let n = bad.len();
        bad[n - 8..n - 4].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(flac_picture(&bad), None);
        // A comment count of 4 billion reads at most what is there.
        let mut huge = comments(&["TITLE=x"]);
        huge[7..11].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut t = Tags::default();
        vorbis_comments(&huge, &mut t);
        assert_eq!(t.title.as_deref(), Some("x"));
    }

    fn page(packets: &[&[u8]]) -> Vec<u8> {
        let mut lacing = Vec::new();
        for p in packets {
            let mut n = p.len();
            while n >= 255 { lacing.push(255u8); n -= 255; }
            lacing.push(n as u8);
        }
        let mut v = b"OggS".to_vec();
        v.extend_from_slice(&[0; 22]);
        v.push(lacing.len() as u8);
        v.extend_from_slice(&lacing);
        for p in packets { v.extend_from_slice(p); }
        v
    }

    #[test]
    fn opus_tags_from_the_second_packet() {
        let mut tags = b"OpusTags".to_vec();
        tags.extend_from_slice(&comments(&["TITLE=Op", "ALBUM=Al"]));
        let o = [page(&[b"OpusHead........"]), page(&[&tags])].concat();
        let t = read(&o, &[]);
        assert_eq!((t.title.as_deref(), t.album.as_deref()), (Some("Op"), Some("Al")));
    }

    #[test]
    fn id3v1_fills_only_what_is_missing() {
        let mut tail = vec![0u8; 128];
        tail[..3].copy_from_slice(b"TAG");
        tail[3..7].copy_from_slice(b"Old!");
        tail[33..35].copy_from_slice(b"V1");
        tail[93..97].copy_from_slice(b"1987");
        tail[126] = 5;
        let t = read(&id3v24(&[frame4(b"TIT2", b"\x03New\x00", 0)]), &tail);
        assert_eq!((t.title.as_deref(), t.artist.as_deref(), t.year, t.track), (Some("New"), Some("V1"), Some(1987), Some(5)));
    }

    #[test]
    fn a_junk_id3_frame_still_leaves_the_flac_behind_it() {
        let mut tag = b"ID3\x04\x00\x00".to_vec();
        tag.extend_from_slice(&ss(10));
        tag.extend_from_slice(b"\xff\xfe\xfd\xfc\x80\x80\x80\x80\x00\x00"); // not UTF-8, not synchsafe
        let c = comments(&["TITLE=Behind"]);
        let mut f = b"fLaC".to_vec();
        f.push(0x84); f.extend_from_slice(&(c.len() as u32).to_be_bytes()[1..]); f.extend_from_slice(&c);
        tag.extend_from_slice(&f);
        assert_eq!(read(&tag, &[]).title.as_deref(), Some("Behind"));
    }

    #[test]
    fn another_streams_pages_are_skipped() {
        let mut tags = b"OpusTags".to_vec();
        tags.extend_from_slice(&comments(&["TITLE=Mine"]));
        let mut theirs = page(&[b"\x03vorbisXXXX"]);
        theirs[14] = 9; // another serial
        let mut other_tags = b"OpusTags".to_vec();
        other_tags.extend_from_slice(&comments(&["TITLE=Theirs"]));
        let mut theirs2 = page(&[&other_tags]);
        theirs2[14] = 9;
        let o = [page(&[b"OpusHead"]), theirs, theirs2, page(&[&tags])].concat();
        assert_eq!(read(&o, &[]).title.as_deref(), Some("Mine"));
    }

    /// Every byte of good tags changed and every cut: no panic (a stand-in
    /// for the fuzz target).
    #[test]
    fn changed_and_cut_tags_never_panic() {
        let mut tags = b"OpusTags".to_vec();
        tags.extend_from_slice(&comments(&["TITLE=Op"]));
        let goods = [
            id3v24(&[frame4(b"TIT2", b"\x01\xff\xfeS\x00", 0), frame4(b"APIC", b"\x01m\x00\x03\xff\xfe\x00\x00PIC", 0)]),
            [b"fLaC".to_vec(), vec![0x84, 0, 0, 16], comments(&["A=b"])].concat(),
            [page(&[b"OpusHead"]), page(&[&tags])].concat(),
        ];
        for good in goods {
            for i in 0..good.len() {
                for v in [0u8, 0x7f, 0x80, 0xff] {
                    let mut b = good.clone();
                    b[i] = v;
                    let t = read(&b, &b);
                    assert!(t.title.as_ref().is_none_or(|s| s.len() <= MAX_VALUE));
                }
                let _ = read(&good[..i], &good[..i]);
            }
        }
    }
}
