//! The system's image decoder (app-composition.md C6, dev-tools.md §3.5).
//!
//! `org.atrium.image-decode`: portcullisd starts it for an app whose
//! manifest names `decoders = ["image"]` (`SystemWorker`), in a one-shot
//! jail with no capability, as `_imagedec`. It enters capability mode, then
//! answers calls on its standard input, [`Decode`] (version 1, answered
//! with a [`Picture`]) and [`DecodeSized`] (version 2, answered with a
//! [`PictureSized`]): one decoder serves apps built with either SDK, since
//! every app's pictures come from it. The picture is the file
//! that came with the call, read up to navigator-image's encoded ceiling,
//! decoded by its memory-safe decoders into the box asked for, and sent
//! back as RGBA. The app never parses the bytes; this jail holds nothing
//! but them.

use std::fs::File;

use atrium_assets::{Decode, DecodeFacts, DecodeSized, Picture, PictureFacts, PictureSized};

pub mod exif;
use atrium_message::{Bounds, Message, Reader, Registry, Ty, Wire};
use navigator_image::image::{decode_unaddressed, Ceilings, MAX_ENCODED_IMAGE_BYTES};

/// The largest natural frame held while one picture decodes: the jail's
/// memory limit is 256 MiB, and the answer is at most 64 MiB of it.
pub const FRAME: usize = 96 << 20;

/// One call: the picture in `file`, fitted into the box.
///
/// The file is read from its start with `pread`, whatever its offset: a
/// caller that sends the same descriptor (or a dup of it) again gets the
/// picture again, not the empty rest of it.
pub fn decode(req: Call, file: Option<File>) -> Result<Reply, String> {
    let file = file.ok_or("no picture came with the call")?;
    let bytes = read_from_start(&file, MAX_ENCODED_IMAGE_BYTES + 1).map_err(|e| format!("reading the picture: {e}"))?;
    match req {
        Call::Plain(d) => decode_bytes(&bytes, d.max_width, d.max_height).map(|p| Reply::Plain(p.split().0)),
        Call::Sized(d) => decode_bytes(&bytes, d.max_width, d.max_height).map(Reply::Sized),
        Call::Facts(d) => {
            let p = decode_bytes(&bytes, d.max_width, d.max_height)?;
            let f = exif::facts(&bytes);
            Ok(Reply::Facts(PictureFacts {
                width: p.width, height: p.height, rgba: p.rgba,
                natural_width: p.natural_width, natural_height: p.natural_height,
                taken_from: match (&f.taken, f.original) { (None, _) => 0, (Some(_), true) => 1, (Some(_), false) => 2 },
                taken: f.taken.unwrap_or_default(), orientation: f.orientation.map_or(0, u32::from),
            }))
        }
    }
}

/// A call, told apart by its frame's version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    Plain(Decode),
    Sized(DecodeSized),
    Facts(DecodeFacts),
}

/// The answer, in the version the call was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    Plain(Picture),
    Sized(PictureSized),
    Facts(PictureFacts),
}

// A call is read only as a frame (its version says which), and a reply is
// only written as one; the bare `Wire` forms are the newest version's.
impl Wire for Call {
    fn put(&self, w: &mut Vec<u8>) {
        match self { Call::Plain(d) => d.put(w), Call::Sized(d) => d.put(w), Call::Facts(d) => d.put(w) }
    }
    fn get(r: &mut Reader<'_>, b: &Bounds) -> Result<Self, atrium_message::Error> {
        DecodeSized::get(r, b).map(Call::Sized)
    }
    fn ty(reg: &mut Registry, b: &Bounds) -> Ty { DecodeSized::ty(reg, b) }
}

impl Message for Call {
    const NAME: &'static str = "ImageDecodeCall";
    const VERSION: u32 = DecodeSized::VERSION;

    fn to_frame(&self) -> Vec<u8> {
        match self { Call::Plain(d) => d.to_frame(), Call::Sized(d) => d.to_frame(), Call::Facts(d) => d.to_frame() }
    }
    fn from_frame(b: &[u8], max: usize) -> Result<Self, atrium_message::Error> {
        let v = Reader::new(b).varint(32)?;
        if v == Decode::VERSION as u64 {
            Decode::from_frame(b, max).map(Call::Plain)
        } else if v == DecodeFacts::VERSION as u64 {
            DecodeFacts::from_frame(b, max).map(Call::Facts)
        } else {
            DecodeSized::from_frame(b, max).map(Call::Sized)
        }
    }
}

impl Wire for Reply {
    fn put(&self, w: &mut Vec<u8>) {
        match self { Reply::Plain(p) => p.put(w), Reply::Sized(p) => p.put(w), Reply::Facts(p) => p.put(w) }
    }
    fn get(r: &mut Reader<'_>, b: &Bounds) -> Result<Self, atrium_message::Error> {
        PictureSized::get(r, b).map(Reply::Sized)
    }
    fn ty(reg: &mut Registry, b: &Bounds) -> Ty { PictureSized::ty(reg, b) }
}

impl Message for Reply {
    const NAME: &'static str = "ImageDecodeReply";
    const VERSION: u32 = PictureSized::VERSION;

    fn to_frame(&self) -> Vec<u8> {
        match self { Reply::Plain(p) => p.to_frame(), Reply::Sized(p) => p.to_frame(), Reply::Facts(p) => p.to_frame() }
    }
    fn from_frame(b: &[u8], max: usize) -> Result<Self, atrium_message::Error> {
        let v = Reader::new(b).varint(32)?;
        if v == Picture::VERSION as u64 {
            Picture::from_frame(b, max).map(Reply::Plain)
        } else if v == PictureFacts::VERSION as u64 {
            PictureFacts::from_frame(b, max).map(Reply::Facts)
        } else {
            PictureSized::from_frame(b, max).map(Reply::Sized)
        }
    }
}

/// Up to `cap` bytes of `file` from offset 0, leaving its offset alone.
pub fn read_from_start(file: &File, cap: usize) -> std::io::Result<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let mut out = Vec::new();
    let mut buf = vec![0u8; 1 << 16];
    while out.len() < cap {
        let want = buf.len().min(cap - out.len());
        let n = match file.read_at(&mut buf[..want], out.len() as u64) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

/// `bytes` fitted into `max_w` × `max_h`.
pub fn decode_bytes(bytes: &[u8], max_w: u32, max_h: u32) -> Result<PictureSized, String> {
    let (max_w, max_h) = (max_w.clamp(1, atrium_assets::MAX_SIDE), max_h.clamp(1, atrium_assets::MAX_SIDE));
    // The answer is checked against the box below; the budget is the
    // largest answer there is, since a decoder may reduce in steps through
    // sizes above the box.
    let budget = atrium_assets::MAX_SIDE as usize * atrium_assets::MAX_SIDE as usize * 4;
    let (target, natural) = box_for(bytes, max_w, max_h);
    let c = Ceilings { budget, frame: FRAME.max(budget), target: Some(target), ..Ceilings::default() };
    let mut px = decode_unaddressed(bytes, c).map_err(|e| e.to_string())?;
    if px.rgba.len() != px.width as usize * px.height as usize * 4 {
        return Err("the decoder's pixels don't match its size".into());
    }
    // navigator-image reduces to cover its target, rounding up, so one side
    // can come out over the box (a pixel, or more for a picture whose short
    // side is under a pixel at this box): what is over is cut off.
    if px.width > max_w || px.height > max_h {
        // Over on both sides, it ignored the box. Over on one side by more
        // is a picture whose short side is under a pixel at this box.
        if px.width > max_w && px.height > max_h {
            return Err(format!("decoded to {}x{}, outside the {max_w}x{max_h} asked for", px.width, px.height));
        }
        let (w, h) = (px.width.min(max_w), px.height.min(max_h));
        px.rgba = crop(&px.rgba, px.width, w, h);
        (px.width, px.height) = (w, h);
    }
    if px.width == 0 || px.height == 0 {
        return Err("decoded to nothing".into());
    }
    let (natural_width, natural_height) = natural.unwrap_or((px.width, px.height));
    Ok(PictureSized { width: px.width, height: px.height, rgba: px.rgba, natural_width, natural_height })
}

/// The top-left `w × h` of RGBA pixels `stride_w` wide.
fn crop(rgba: &[u8], stride_w: u32, w: u32, h: u32) -> Vec<u8> {
    let (stride, row) = (stride_w as usize * 4, w as usize * 4);
    rgba.chunks_exact(stride).take(h as usize).flat_map(|r| &r[..row]).copied().collect()
}

pub(crate) fn fit_box_dims(w: f64, h: f64, max_w: u32, max_h: u32, allow_upscale: bool) -> (u32, u32) {
    if max_w == 0 || max_h == 0 {
        return (max_w, max_h);
    }
    if !(w > 0.0 && h > 0.0 && w.is_finite() && h.is_finite()) {
        return (max_w, max_h);
    }
    let mut k = (max_w as f64 / w).min(max_h as f64 / h);
    if !allow_upscale {
        k = k.min(1.0);
    }
    (((w * k).round() as u32).clamp(1, max_w), ((h * k).round() as u32).clamp(1, max_h))
}

/// The size to decode into: the largest size of the picture's own shape
/// in the box (the decoders fill the target they are given, and SVG is
/// stretched to it). A raster picture is never enlarged. Also the
/// picture's own size, rounded and within `1..=MAX_NATURAL_SIDE`, when it
/// could be read.
fn box_for(bytes: &[u8], max_w: u32, max_h: u32) -> ((u32, u32), Option<(u32, u32)>) {
    use navigator_image::image::{natural_size, sniff, Format};
    let (w, h, up) = if sniff(bytes) == Ok(Format::Svg) {
        // Refused here, it is refused again (with its reason) when drawn.
        let Ok((tree, _)) = navigator_svg::load(bytes) else { return ((max_w, max_h), None) };
        let s = tree.size();
        (s.width() as f64, s.height() as f64, true)
    } else {
        let Ok((_, w, h)) = natural_size(bytes) else { return ((max_w, max_h), None) };
        if w > 0 && h > 0 {
            return (cover_target(w, h, max_w, max_h), natural_side(w as f64).zip(natural_side(h as f64)));
        }
        (w as f64, h as f64, false)
    };
    (fit_box_dims(w, h, max_w, max_h, up), natural_side(w).zip(natural_side(h)))
}

/// The target for navigator-image's reduction, which covers its target
/// (the larger of the two ratios wins, rounded up): the limiting side at
/// the box, the other rounded down, so what comes back is inside the box.
/// A picture that fits is never enlarged.
fn cover_target(nw: u32, nh: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if nw <= max_w && nh <= max_h {
        return (nw, nh);
    }
    let (w, h, bw, bh) = (nw as u64, nh as u64, max_w as u64, max_h as u64);
    if bw * h <= bh * w {
        (max_w, ((h * bw) / w).max(1) as u32)
    } else {
        (((w * bh) / h).max(1) as u32, max_h)
    }
}

fn natural_side(v: f64) -> Option<u32> {
    let max = atrium_assets::MAX_NATURAL_SIDE as f64;
    (v.is_finite() && v > 0.0).then(|| v.round().clamp(1.0, max) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><rect x="2" y="2" width="20" height="20" fill="#c06030"/></svg>"##;

    #[test]
    fn an_icon_is_drawn_at_the_box() {
        let p = decode_bytes(SVG, 48, 48).unwrap();
        assert_eq!((p.width, p.height), (48, 48));
        // The middle is the rect's colour, opaque.
        let i = (24 * 48 + 24) * 4;
        assert_eq!(&p.rgba[i..i + 4], &[0xc0, 0x60, 0x30, 0xff]);
        // A corner is outside it: clear.
        assert_eq!(p.rgba[3], 0);
        atrium_assets::check(&p.split().0, 48, 48).unwrap();
    }

    #[test]
    fn what_it_refuses() {
        assert!(decode_bytes(b"not a picture", 16, 16).is_err());
        assert!(decode_bytes(b"", 16, 16).is_err());
        // Script and outside references are not in the strict profile.
        let bad = br#"<svg xmlns="http://www.w3.org/2000/svg"><script>x()</script></svg>"#;
        assert!(decode_bytes(bad, 16, 16).is_err());
        assert!(decode(Call::Plain(Decode { max_width: 4, max_height: 4 }), None).is_err());
    }

    #[test]
    fn a_raster_picture_is_fitted_and_never_enlarged() {
        let png = |w: u32, h: u32| {
            let mut out = Vec::new();
            let mut e = png::Encoder::new(&mut out, w, h);
            e.set_color(png::ColorType::Rgba);
            let mut wr = e.write_header().unwrap();
            wr.write_image_data(&[0x30, 0x90, 0x40, 0xff].repeat((w * h) as usize)).unwrap();
            drop(wr);
            out
        };
        let p = decode_bytes(&png(200, 100), 64, 64).unwrap();
        assert_eq!((p.width, p.height), (64, 32));
        assert_eq!((p.natural_width, p.natural_height), (200, 100));
        assert_eq!(&p.rgba[..4], &[0x30, 0x90, 0x40, 0xff]);
        let p = decode_bytes(&png(10, 5), 64, 64).unwrap();
        assert_eq!((p.width, p.height), (10, 5));
    }

    #[test]
    fn every_box_is_kept_to() {
        // The decoders round their own way; the box asked of them must
        // leave room for it, whatever the shape.
        for (w, h) in [(300u32, 200u32), (200, 300), (1000, 333), (7, 3)] {
            let png = {
                let mut out = Vec::new();
                let mut e = png::Encoder::new(&mut out, w, h);
                e.set_color(png::ColorType::Rgba);
                let mut wr = e.write_header().unwrap();
                wr.write_image_data(&vec![0x80; (w * h * 4) as usize]).unwrap();
                drop(wr);
                out
            };
            for b in [1u32, 2, 3, 17, 43, 64, 99, 128, 255] {
                for (bw, bh) in [(b, b), (b, 64), (64, b)] {
                    let p = decode_bytes(&png, bw, bh).unwrap_or_else(|e| panic!("{w}x{h} into {bw}x{bh}: {e}"));
                    assert!(p.width <= bw && p.height <= bh);
                }
            }
        }
    }

    /// An open file holding [`SVG`].
    fn svg_file() -> std::fs::File {
        use std::io::Write;
        let path = std::env::temp_dir().join(format!("image-decode-facts-{}.svg", std::process::id()));
        std::fs::File::create(&path).unwrap().write_all(SVG).unwrap();
        let f = std::fs::File::open(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        f
    }

    #[test]
    fn the_same_descriptor_decodes_twice() {
        use std::io::{Seek, SeekFrom, Write};
        let path = std::env::temp_dir().join(format!("image-decode-twice-{}.svg", std::process::id()));
        std::fs::File::create(&path).unwrap().write_all(SVG).unwrap();
        let f = std::fs::File::open(&path).unwrap();
        let req = || Call::Sized(DecodeSized { max_width: 8, max_height: 8 });
        let a = decode(req(), Some(f.try_clone().unwrap())).unwrap();
        // A dup shares the offset; at the end, it still reads from the start.
        let mut g = f.try_clone().unwrap();
        g.seek(SeekFrom::End(0)).unwrap();
        let b = decode(req(), Some(g)).unwrap();
        assert_eq!(a, b);
        let Reply::Sized(b) = b else { panic!("a sized call answered plain") };
        assert_eq!((b.natural_width, b.natural_height), (24, 24));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn each_call_is_answered_in_its_own_version() {
        let max = 1 << 10;
        let plain = Call::from_frame(&Decode { max_width: 8, max_height: 8 }.to_frame(), max).unwrap();
        assert_eq!(plain, Call::Plain(Decode { max_width: 8, max_height: 8 }));
        let sized = Call::from_frame(&DecodeSized { max_width: 8, max_height: 8 }.to_frame(), max).unwrap();
        assert_eq!(sized, Call::Sized(DecodeSized { max_width: 8, max_height: 8 }));
        let facts = Call::from_frame(&DecodeFacts { max_width: 8, max_height: 8 }.to_frame(), max).unwrap();
        assert_eq!(facts, Call::Facts(DecodeFacts { max_width: 8, max_height: 8 }));
        assert!(Call::from_frame(&[4, 8, 8], max).is_err());
        assert!(Call::from_frame(&[], max).is_err());

        // An app built before DecodeSized reads its answer as a Picture v1.
        let p = decode_bytes(SVG, 8, 8).unwrap();
        let old = Reply::Plain(p.clone().split().0).to_frame();
        assert_eq!(Picture::from_frame(&old, 1 << 20).unwrap(), p.clone().split().0);
        let new = Reply::Sized(p.clone()).to_frame();
        assert_eq!(PictureSized::from_frame(&new, 1 << 20).unwrap(), p);
        assert!(Picture::from_frame(&new, 1 << 20).is_err());
        // A facts call on a picture with no EXIF: the facts are empty.
        let Reply::Facts(f) = decode(Call::Facts(DecodeFacts { max_width: 8, max_height: 8 }), Some(svg_file())).unwrap() else {
            panic!("a facts call answered otherwise")
        };
        assert_eq!((f.width, f.taken.as_str(), f.orientation), (p.width, "", 0));
        assert!(PictureSized::from_frame(&Reply::Facts(f).to_frame(), 1 << 20).is_err());
    }

    #[test]
    fn fit_box_dims_guards_zero_and_non_finite() {
        assert_eq!(fit_box_dims(f64::NAN, 10.0, 32, 32, false), (32, 32));
        assert_eq!(fit_box_dims(0.0, 10.0, 32, 32, true), (32, 32));
        assert_eq!(fit_box_dims(10.0, 10.0, 0, 32, false), (0, 32));
        assert_eq!(fit_box_dims(200.0, 100.0, 64, 64, false), (64, 32));
        assert_eq!(fit_box_dims(10.0, 5.0, 64, 64, false), (10, 5));
        assert_eq!(fit_box_dims(10.0, 5.0, 64, 64, true), (64, 32));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_fit_box_dims_bounds() {
        let w = kani::any::<u8>();
        let h = kani::any::<u8>();
        let max_w = kani::any::<u8>() as u32;
        let max_h = kani::any::<u8>() as u32;
        kani::assume(w >= 1 && w <= 64);
        kani::assume(h >= 1 && h <= 64);
        kani::assume(max_w >= 1 && max_w <= 64);
        kani::assume(max_h >= 1 && max_h <= 64);
        let up: bool = kani::any();
        let (ow, oh) = fit_box_dims(w as f64, h as f64, max_w, max_h, up);
        assert!(ow >= 1 && ow <= max_w);
        assert!(oh >= 1 && oh <= max_h);
        if !up {
            assert!(ow <= w as u32 && oh <= h as u32);
        }
    }
}
