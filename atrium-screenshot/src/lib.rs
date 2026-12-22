//! Screenshot (docs/spec/screenshot.md §4): the pictures Forum takes for
//! the person. Each comes on the document channel as a sealed memory file
//! of BGRA rows, typed `image/x-atrium-bgra; width=W; height=H`; this part
//! checks it, keeps the last few, makes the preview tiles and the PNG, and
//! routes the picker's answer to Save. The window is in [`ui`], the
//! channel and the picker in the binary.

pub mod cli;
pub mod ui;

use std::fs::File;
use std::os::fd::AsRawFd;
use std::sync::Arc;

use limen::picker::ToParent;
use limen::proto::EmbedId;

/// The type a picture arrives as.
pub const MIME: &str = "image/x-atrium-bgra";
/// The most pixels in one picture (as Forum's and frescod's bound).
pub const MAX_PIXELS: u64 = 1 << 25;
/// Pictures kept, newest last.
pub const KEEP: usize = 4;
/// The most bytes kept in all (PNGs and preview tiles): the newest always
/// fits, since one picture is at most [`MAX_PNG_BYTES`] and a preview.
pub const KEEP_BYTES: u64 = 160 << 20;
/// The most bytes in one picture's PNG: its raw size and a little, which
/// deflate stays within even for pixels that don't compress. A larger one
/// is refused, so the budget holds whatever the picture shows.
pub const MAX_PNG_BYTES: u64 = MAX_PIXELS * 4 + (MAX_PIXELS * 4) / 16 + (1 << 20);
/// The most bytes in one preview's tiles.
pub const MAX_PREVIEW_BYTES: u64 = (PREVIEW_SIDE as u64) * (PREVIEW_SIDE as u64) * 4;
/// The preview's longest side, in pixels.
pub const PREVIEW_SIDE: u32 = 2048;
/// A preview tile's side: each tile is one image of at most 4 MiB.
pub const TILE: u32 = 1024;

/// Why a picture wasn't taken in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// Not `image/x-atrium-bgra` with a width and height.
    Type,
    /// No pixels, or more than [`MAX_PIXELS`]: the size it said.
    Size(u64, u64),
    /// Its PNG came out larger than [`MAX_PNG_BYTES`].
    TooBusy,
    /// Not sealed against changes, or not the length its size says.
    Unsealed,
    Read(String),
}

impl Refused {
    pub fn words(&self) -> String {
        match self {
            Refused::Type => "That isn't a screenshot.".into(),
            Refused::Size(0, _) | Refused::Size(_, 0) => "A screenshot with no pixels wasn't opened.".into(),
            Refused::Size(w, h) => format!("A {w} × {h} screenshot is too large to open."),
            Refused::TooBusy => "The screenshot is too large to keep as a PNG.".into(),
            Refused::Unsealed => "The screenshot could have been changed after it was taken, so it wasn't opened.".into(),
            Refused::Read(e) => format!("The screenshot couldn't be read ({e})."),
        }
    }
}

/// The width and height in `image/x-atrium-bgra; width=W; height=H`.
/// Nothing else is taken: no other parameter, no repeat, no spaces inside.
pub fn parse_type(mime: &str) -> Result<(u32, u32), Refused> {
    let mut parts = mime.split(';').map(str::trim);
    if parts.next() != Some(MIME) {
        return Err(Refused::Type);
    }
    let num = |p: Option<&str>, key: &str| -> Result<u32, Refused> {
        let v = p.and_then(|p| p.strip_prefix(key)).and_then(|v| v.strip_prefix('=')).ok_or(Refused::Type)?;
        if v.is_empty() || v.len() > 10 || !v.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Refused::Type);
        }
        v.parse().map_err(|_| Refused::Type)
    };
    let w = num(parts.next(), "width")?;
    let h = num(parts.next(), "height")?;
    if parts.next().is_some() {
        return Err(Refused::Type);
    }
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_PIXELS {
        return Err(Refused::Size(w.into(), h.into()));
    }
    Ok((w, h))
}

/// Whether `file` is sealed against writes, growth and shrinking.
fn sealed(file: &File) -> bool {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        // SAFETY: F_GET_SEALS on a descriptor we hold; it reads nothing of ours.
        let seals = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GET_SEALS) };
        let want = libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK;
        seals >= 0 && seals & want == want
    }
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    {
        let _ = file.as_raw_fd();
        false
    }
}

/// The picture in `file`, `width` x `height`, as opaque RGBA: refused
/// unless the file is sealed and exactly as long as its size says.
pub fn read_capture(file: &File, width: u32, height: u32) -> Result<Vec<u8>, Refused> {
    use std::os::unix::fs::FileExt;
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(Refused::Size(width.into(), height.into()));
    }
    if !sealed(file) {
        return Err(Refused::Unsealed);
    }
    let want = u64::from(width) * u64::from(height) * 4;
    let len = file.metadata().map_err(|e| Refused::Read(e.to_string()))?.len();
    if len != want {
        return Err(Refused::Unsealed);
    }
    let mut px = vec![0u8; want as usize];
    let mut got = 0;
    while got < px.len() {
        match file.read_at(&mut px[got..], got as u64) {
            Ok(0) => return Err(Refused::Read("it ended early".into())),
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(Refused::Read(e.to_string())),
        }
    }
    bgra_to_rgba(&mut px);
    Ok(px)
}

/// BGRA to RGBA in place, every pixel opaque (a screenshot is of the
/// screen, which shows nothing through).
pub fn bgra_to_rgba(px: &mut [u8]) {
    for p in px.chunks_exact_mut(4) {
        p.swap(0, 2);
        p[3] = 0xff;
    }
}

/// `rgba` (`width` x `height`) as a PNG.
pub fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    if rgba.len() as u64 != u64::from(width) * u64::from(height) * 4 {
        return Err("the pixels are not the picture's size".into());
    }
    let mut out = Vec::new();
    {
        let mut e = png::Encoder::new(&mut out, width, height);
        e.set_color(png::ColorType::Rgba);
        e.set_depth(png::BitDepth::Eight);
        e.set_compression(png::Compression::Fast);
        let mut w = e.write_header().map_err(|e| e.to_string())?;
        w.write_image_data(rgba).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

/// One preview tile: where it sits in the preview, and its pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tile {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// The preview of `rgba` (`width` x `height`): scaled down (by whole-pixel
/// boxes) to fit [`PREVIEW_SIDE`], in tiles of at most [`TILE`]. Returns
/// the preview's size and its tiles.
pub fn preview(width: u32, height: u32, rgba: &[u8]) -> ((u32, u32), Vec<Tile>) {
    let k = width.max(height).div_ceil(PREVIEW_SIDE).max(1);
    let (pw, ph) = (width.div_ceil(k), height.div_ceil(k));
    let mut tiles = Vec::new();
    for ty in (0..ph).step_by(TILE as usize) {
        for tx in (0..pw).step_by(TILE as usize) {
            let (tw, th) = (TILE.min(pw - tx), TILE.min(ph - ty));
            let mut out = Vec::with_capacity((tw * th * 4) as usize);
            for y in ty..ty + th {
                for x in tx..tx + tw {
                    out.extend_from_slice(&average(width, height, rgba, x * k, y * k, k));
                }
            }
            tiles.push(Tile { x: tx, y: ty, width: tw, height: th, rgba: out });
        }
    }
    ((pw, ph), tiles)
}

/// The mean of the `k` x `k` box at (x0, y0), clipped to the picture.
fn average(width: u32, height: u32, rgba: &[u8], x0: u32, y0: u32, k: u32) -> [u8; 4] {
    let (x1, y1) = ((x0 + k).min(width), (y0 + k).min(height));
    let mut sum = [0u32; 4];
    let mut n = 0u32;
    for y in y0..y1 {
        for x in x0..x1 {
            let i = ((y * width + x) * 4) as usize;
            for c in 0..4 {
                sum[c] += u32::from(rgba[i + c]);
            }
            n += 1;
        }
    }
    let n = n.max(1);
    [(sum[0] / n) as u8, (sum[1] / n) as u8, (sum[2] / n) as u8, (sum[3] / n) as u8]
}

/// `n` bytes in words: "812 KB", "3.4 MB".
pub fn bytes_words(n: u64) -> String {
    match n {
        n if n < 1000 => format!("{n} bytes"),
        n if n < 1_000_000 => format!("{} KB", n.div_ceil(1000)),
        n => format!("{:.1} MB", n as f64 / 1e6),
    }
}

/// A picture off the document channel, checked: its size and RGBA. `mime`
/// is the type portcullisd gave it.
pub fn take_in(mime: &str, file: &File) -> Result<(u32, u32, Vec<u8>), Refused> {
    let (w, h) = parse_type(mime)?;
    Ok((w, h, read_capture(file, w, h)?))
}

/// The name a picture is saved under: `Screenshot 2026-12-22 at 04.15.30.png`.
pub fn name_at(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> String {
    format!("Screenshot {y:04}-{mo:02}-{d:02} at {h:02}.{mi:02}.{s:02}.png")
}

/// A picture made ready to keep: its PNG and its preview. The raw pixels
/// are gone by the time it reaches the window.
#[derive(Debug, Clone)]
pub struct Taken {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub png: Vec<u8>,
    /// The preview's size, and its tiles.
    pub preview: (u32, u32),
    pub tiles: Vec<Tile>,
}

impl Taken {
    /// `rgba` (`width` x `height`) as a PNG and a preview; `rgba` is freed
    /// before this returns.
    pub fn make(name: String, width: u32, height: u32, rgba: Vec<u8>) -> Result<Taken, Refused> {
        let png = encode_png(width, height, &rgba).map_err(Refused::Read)?;
        if png.len() as u64 > MAX_PNG_BYTES {
            return Err(Refused::TooBusy);
        }
        let (preview, tiles) = preview(width, height, &rgba);
        drop(rgba);
        Ok(Taken { name, width, height, png, preview, tiles })
    }
}

/// The local time now, as the name a picture is saved under.
pub fn name_now() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as libc::time_t).unwrap_or(0);
    // SAFETY: an all-zero tm is a valid value for localtime_r to fill.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are to live locals for the call.
    if unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
        return "Screenshot.png".into();
    }
    let n = |v: libc::c_int| u32::try_from(v).unwrap_or(0);
    name_at(tm.tm_year + 1900, n(tm.tm_mon + 1), n(tm.tm_mday), n(tm.tm_hour), n(tm.tm_min), n(tm.tm_sec))
}

/// One picture kept.
#[derive(Debug, Clone)]
pub struct Shot {
    pub id: u64,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub png: Arc<Vec<u8>>,
    pub preview: (u32, u32),
    pub tiles: Arc<Vec<Tile>>,
    /// The name it was saved under, once saved.
    pub saved: Option<String>,
}

impl Shot {
    /// The bytes it holds.
    pub fn bytes(&self) -> u64 {
        self.png.len() as u64 + self.tiles.iter().map(|t| t.rgba.len() as u64).sum::<u64>()
    }
}

/// The pictures kept: at most [`KEEP`], [`KEEP_BYTES`] in all; the oldest
/// go first, before the new one is put in. `at` is the one shown.
#[derive(Debug, Default)]
pub struct Shots {
    pub list: Vec<Shot>,
    pub at: usize,
    next: u64,
}

impl Shots {
    /// Keep a new picture and show it; its id.
    pub fn push(&mut self, t: Taken) -> u64 {
        self.next += 1;
        let shot = Shot { id: self.next, name: t.name, width: t.width, height: t.height, png: Arc::new(t.png), preview: t.preview, tiles: Arc::new(t.tiles), saved: None };
        let held = |l: &[Shot]| l.iter().map(Shot::bytes).sum::<u64>();
        while !self.list.is_empty() && (self.list.len() >= KEEP || held(&self.list) + shot.bytes() > KEEP_BYTES) {
            self.list.remove(0);
        }
        let id = shot.id;
        self.list.push(shot);
        self.at = self.list.len() - 1;
        id
    }

    /// The bytes held in all.
    pub fn bytes(&self) -> u64 {
        self.list.iter().map(Shot::bytes).sum()
    }

    pub fn current(&self) -> Option<&Shot> {
        self.list.get(self.at)
    }

    pub fn by_id(&mut self, id: u64) -> Option<&mut Shot> {
        self.list.iter_mut().find(|s| s.id == id)
    }

    /// Show the one `d` away, if there is one.
    pub fn go(&mut self, d: isize) -> bool {
        let to = self.at as isize + d;
        if to < 0 || to as usize >= self.list.len() {
            return false;
        }
        self.at = to as usize;
        true
    }
}

/// The most bytes the app holds for pictures at once: the opener thread
/// reading one (raw, its PNG, its preview) while the window keeps
/// [`KEEP_BYTES`] (the newest included), draws one preview, and an open
/// Save holds one more PNG (perhaps of a picture since let go). The
/// manifest's memory limit leaves room for the rest.
pub const PEAK_BYTES: u64 = (MAX_PIXELS * 4 + MAX_PNG_BYTES + MAX_PREVIEW_BYTES) + KEEP_BYTES + MAX_PREVIEW_BYTES + MAX_PNG_BYTES;

/// A Save the picker is up for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Picking {
    /// Picture `id`'s PNG, taken when Save was pressed.
    Save { id: u64, png: Arc<Vec<u8>> },
    /// Answered: any more descriptors are closed.
    Spent,
}

/// What to do with one descriptor-carrying message from the picker.
#[derive(Debug, PartialEq, Eq)]
pub enum Answer<F> {
    /// Write `png` over this new file.
    Save { id: u64, png: Arc<Vec<u8>>, name: String, file: F },
    /// The place chosen can't be written.
    ReadOnly { id: u64 },
    /// Not for the open request: close the descriptor (if any).
    Drop { file: Option<F>, why: &'static str },
}

/// `msg` and `fd` came together from embed `embed`; `picking` is the open
/// Save, if any. A matching answer spends it, so a second descriptor for
/// one Save is never written to.
pub fn route<F>(picking: &mut Option<(EmbedId, Picking)>, embed: EmbedId, msg: Option<ToParent>, fd: Option<F>) -> Answer<F> {
    let Some((pid, what)) = picking.as_mut() else {
        return Answer::Drop { file: fd, why: "no request open" };
    };
    if *pid != embed {
        return Answer::Drop { file: fd, why: "from another embed" };
    }
    match (msg, fd, std::mem::replace(what, Picking::Spent)) {
        (Some(ToParent::File { name, write: true, .. }), Some(file), Picking::Save { id, png }) => Answer::Save { id, png, name, file },
        (Some(ToParent::File { write: false, .. }), file, Picking::Save { id, .. }) => {
            drop(file);
            Answer::ReadOnly { id }
        }
        (_, file, Picking::Spent) => Answer::Drop { file, why: "a second descriptor for one request" },
        (_, file, _) => Answer::Drop { file, why: "an odd message with a descriptor" },
    }
}

/// Write `bytes` over `file` from its start, cutting it to their length.
pub fn write_over(file: &File, bytes: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.set_len(0)?;
    file.write_all_at(bytes, 0)?;
    file.sync_data()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_type_is_exactly_the_one_forum_sends() {
        assert_eq!(parse_type("image/x-atrium-bgra; width=1280; height=800"), Ok((1280, 800)));
        for bad in [
            "image/png",
            "image/x-atrium-bgra",
            "image/x-atrium-bgra; height=800; width=1280",
            "image/x-atrium-bgra; width=1280; height=800; extra=1",
            "image/x-atrium-bgra; width=+1280; height=800",
            "image/x-atrium-bgra; width=12 80; height=800",
            "image/x-atrium-bgra; width=99999999999; height=1",
        ] {
            assert_eq!(parse_type(bad), Err(Refused::Type), "{bad}");
        }
        assert_eq!(parse_type("image/x-atrium-bgra; width=0; height=800"), Err(Refused::Size(0, 800)));
        assert_eq!(parse_type("image/x-atrium-bgra; width=8193; height=4096"), Err(Refused::Size(8193, 4096)));
        assert!(Refused::Size(8193, 4096).words().contains("8193 × 4096"));
    }

    #[cfg(target_os = "linux")]
    fn memfd(bytes: &[u8], seal: bool) -> File {
        use std::io::Write;
        use std::os::fd::FromRawFd;
        // SAFETY: a NUL-terminated name; memfd_create returns a new descriptor or -1.
        let fd = unsafe { libc::memfd_create(c"t".as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
        assert!(fd >= 0);
        // SAFETY: `fd` was just returned and is owned by no one else.
        let mut f = unsafe { File::from_raw_fd(fd) };
        f.write_all(bytes).unwrap();
        if seal {
            // SAFETY: F_ADD_SEALS on our own descriptor.
            assert_eq!(unsafe { libc::fcntl(f.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK) }, 0);
        }
        f
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_sealed_capture_of_its_own_size_is_read() {
        let bgra = [10u8, 20, 30, 0, 1, 2, 3, 4];
        assert_eq!(read_capture(&memfd(&bgra, true), 2, 1), Ok(vec![30, 20, 10, 255, 3, 2, 1, 255]));
        assert_eq!(read_capture(&memfd(&bgra, false), 2, 1), Err(Refused::Unsealed), "unsealed");
        assert_eq!(read_capture(&memfd(&bgra, true), 1, 1), Err(Refused::Unsealed), "longer than it says");
        assert_eq!(read_capture(&memfd(&bgra, true), 3, 1), Err(Refused::Unsealed), "shorter than it says");
        assert_eq!(read_capture(&memfd(&bgra, true), 0, 1), Err(Refused::Size(0, 1)));
    }

    #[test]
    fn the_png_decodes_to_the_picture() {
        let rgba: Vec<u8> = (0..3 * 2 * 4).map(|i| i as u8).collect();
        let png = encode_png(3, 2, &rgba).unwrap();
        let dec = png::Decoder::new(std::io::Cursor::new(png));
        let mut r = dec.read_info().unwrap();
        let mut buf = vec![0; r.output_buffer_size()];
        let info = r.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height), (3, 2));
        assert_eq!(&buf[..info.buffer_size()], &rgba[..]);
        assert!(encode_png(3, 3, &rgba).is_err());
    }

    #[test]
    fn the_preview_fits_and_tiles() {
        let (w, h) = (5000u32, 1000u32);
        let rgba = [7u8, 8, 9, 255].repeat((w * h) as usize);
        let ((pw, ph), tiles) = preview(w, h, &rgba);
        assert_eq!((pw, ph), (1667, 334), "a third: within 2048");
        assert_eq!(tiles.len(), 2);
        assert!(tiles.iter().all(|t| t.width <= TILE && t.height <= TILE && t.rgba.len() == (t.width * t.height * 4) as usize));
        assert_eq!(&tiles[1].rgba[..4], &[7, 8, 9, 255]);
        let ((sw, sh), small) = preview(2, 2, &[1; 16]);
        assert_eq!(((sw, sh), small.len()), ((2, 2), 1), "a small picture is itself");
    }

    fn taken(name: &str, png: u64, tiles: u64) -> Taken {
        let tiles = if tiles == 0 { Vec::new() } else { vec![Tile { x: 0, y: 0, width: 1, height: 1, rgba: vec![0; tiles as usize] }] };
        Taken { name: name.into(), width: 1, height: 1, png: vec![0; png as usize], preview: (1, 1), tiles }
    }

    #[test]
    fn four_pictures_are_kept_and_the_newest_shown() {
        let mut s = Shots::default();
        for i in 0..6 {
            s.push(taken(&i.to_string(), 100, 16));
        }
        assert_eq!(s.list.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["2", "3", "4", "5"]);
        assert_eq!(s.current().map(|s| s.name.as_str()), Some("5"));
        assert!(!s.go(1) && s.go(-3) && !s.go(-1));
        assert_eq!(name_at(2026, 12, 22, 4, 5, 6), "Screenshot 2026-12-22 at 04.05.06.png");
    }

    #[test]
    fn largest_busiest_pictures_stay_in_budget() {
        // Four of the largest pictures whose PNGs don't compress at all:
        // the oldest go before each new one is kept, never more held than
        // the budget, and the newest is always there.
        let mut s = Shots::default();
        for i in 0..4 {
            s.push(taken(&i.to_string(), MAX_PNG_BYTES, MAX_PREVIEW_BYTES));
            assert!(s.bytes() <= KEEP_BYTES, "{} after {i}", s.bytes());
            assert_eq!(s.current().map(|s| s.name.clone()), Some(i.to_string()));
        }
        assert_eq!(s.list.len(), 1);
        // And mid-size ones share it.
        s.push(taken("a", 40 << 20, MAX_PREVIEW_BYTES));
        s.push(taken("b", 40 << 20, MAX_PREVIEW_BYTES));
        assert_eq!(s.list.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert!(MAX_PNG_BYTES + MAX_PREVIEW_BYTES <= KEEP_BYTES);
        // The manifest's 768M leaves at least 128 MiB beyond the pictures.
        assert!(PEAK_BYTES + (128 << 20) <= 768 << 20, "{} MiB", PEAK_BYTES >> 20);
    }

    #[test]
    fn noise_makes_a_png_about_its_raw_size() {
        // Noise compresses to about its raw size, inside the bound.
        let mut x = 1u32;
        let rgba: Vec<u8> = (0..64 * 64 * 4).map(|_| { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x as u8 }).collect();
        let t = Taken::make("n".into(), 64, 64, rgba).unwrap();
        assert!(t.png.len() as u64 > 64 * 64 * 3, "noise didn't compress: {}", t.png.len());
        assert_eq!(t.preview, (64, 64));
    }

    #[test]
    fn the_picker_s_answer_goes_to_its_save_only() {
        let png = Arc::new(vec![1, 2, 3]);
        let file = |write| Some(ToParent::File { name: "a.png".into(), size: 0, write });
        let mut p = Some((3, Picking::Save { id: 9, png: png.clone() }));
        assert!(matches!(route(&mut p, 4, file(true), Some(1)), Answer::Drop { .. }), "another embed");
        assert_eq!(route(&mut p, 3, file(true), Some(1)), Answer::Save { id: 9, png, name: "a.png".into(), file: 1 });
        assert!(matches!(route(&mut p, 3, file(true), Some(2)), Answer::Drop { file: Some(2), .. }), "spent");
        let mut p = Some((3, Picking::Save { id: 9, png: Arc::new(Vec::new()) }));
        assert_eq!(route(&mut p, 3, file(false), Some(1)), Answer::ReadOnly { id: 9 });
        assert!(matches!(route::<u8>(&mut None, 3, file(true), Some(1)), Answer::Drop { .. }));
    }
}
