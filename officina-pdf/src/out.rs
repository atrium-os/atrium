//! The file every export writes through: pages of content operators, each
//! face embedded once as a subset of the glyphs used, each picture once,
//! colour glyphs as pictures. Write's pages, a sheet's and a deck's slides
//! all go through here, so text, pictures and emoji look alike in each.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, Write};

use folium_content::ops::{write_ops, Op, TjPart};
use folium_syntax::write::{array, dict, int, name, nums, real, reference, text_string, Writer};
use folium_syntax::{Dict, Object, Ref};
use officina_text::paint::Item;

use crate::{font, jpeg_info, pt, pt_f, rgb, uri_ok, FontFiles, Stats, EMOJI_PX};

/// A colour glyph written as a picture: its object, size and where it
/// hangs off the pen (pixels at [`EMOJI_PX`]).
#[derive(Clone, Copy)]
struct Emoji {
    obj: Ref,
    w: u32,
    h: u32,
    left: i32,
    top: i32,
}

/// A face used in the document.
struct FontUse {
    obj: Ref,
    glyphs: BTreeMap<u16, String>,
}

/// One tagged structure item anchored on a page.
pub(crate) struct TagEntry {
    pub tag: String,
    pub page_idx: usize,
    pub mcid: u32,
    pub alt: Option<String>,
}

/// One heading bookmark for `/Outlines`.
pub(crate) struct OutlineEntry {
    pub level: u8,
    pub title: String,
    pub page_idx: usize,
    pub y_pt: f64,
}

/// One tagged segment in a page's content stream.
#[allow(dead_code)]
pub(crate) enum ContentSegment {
    Plain(Vec<Op>),
    Marked { tag: String, mcid: u32, ops: Vec<Op> },
    Artifact(Vec<Op>),
}

/// One page being written: its operators and what they name.
#[derive(Default)]
pub(crate) struct Page {
    pub c: Vec<Op>,
    pub segments: Vec<ContentSegment>,
    annots: Vec<Object>,
    fonts: BTreeSet<u16>,
    xobjects: BTreeMap<String, Ref>,
    gstates: BTreeMap<String, Object>,
    pub tagged_mcids: Vec<(u32, String, Option<String>)>,
}

impl Page {
    /// The graphics state for fill and stroke opacity (0–255); None when
    /// both are opaque.
    pub fn alpha(&mut self, fill: u8, stroke: u8) -> Option<Op> {
        if fill == 255 && stroke == 255 {
            return None;
        }
        let n = format!("A{fill}_{stroke}");
        self.gstates.entry(n.clone()).or_insert_with(|| Object::Dict(dict([("Type", name("ExtGState")), ("ca", real(fill as f64 / 255.0)), ("CA", real(stroke as f64 / 255.0))])));
        Some(Op::GState(n))
    }

    /// A link over `x0, y0, x1, y1` (page points); only http, https and mailto.
    pub fn link(&mut self, r: [f64; 4], uri: &str) {
        if uri_ok(uri) {
            self.annots.push(Object::Dict(dict([
                ("Type", name("Annot")),
                ("Subtype", name("Link")),
                ("Rect", nums(&r)),
                ("Border", array([int(0), int(0), int(0)])),
                ("A", Object::Dict(dict([("S", name("URI")), ("URI", Object::String(uri.as_bytes().into()))]))),
            ])));
        }
    }

    /// Appends a pre-built PDF annotation dictionary (e.g., `/Link` or `/Text`).
    pub fn push_annot(&mut self, annot: Object) {
        self.annots.push(annot);
    }
}

/// The file being written.
#[derive(Clone, Copy)]
struct PictureObject {
    object: Ref,
    /// Retained source rectangle as fractions of the original image.
    source: [f64; 4],
}

pub(crate) struct Pdf<W: Write> {
    o: Writer<W>,
    catalog: Ref,
    tree: Ref,
    info: Ref,
    kids: Vec<Ref>,
    fonts_used: BTreeMap<u16, FontUse>,
    pictures: HashMap<u64, Option<PictureObject>>,
    color_faces: HashMap<u16, bool>,
    emoji: HashMap<(u16, u16), Option<Emoji>>,
    pub stats: Stats,
}

impl<W: Write> Pdf<W> {
    pub fn new(out: W) -> io::Result<Self> {
        let mut o = Writer::new(out, "1.7")?;
        let (catalog, tree, info) = (o.reserve(), o.reserve(), o.reserve());
        Ok(Self { o, catalog, tree, info, kids: Vec::new(), fonts_used: BTreeMap::new(), pictures: HashMap::new(), color_faces: HashMap::new(), emoji: HashMap::new(), stats: Stats::default() })
    }

    /// Picture `key` (written once, from `bytes` the first time) named in
    /// `page`'s resources; None when it can't be read.
    pub fn picture(&mut self, page: &mut Page, key: u64, bytes: impl FnOnce() -> Option<Vec<u8>>) -> io::Result<Option<String>> {
        self.register_picture(page, key, |out| match bytes() {
            Some(bytes) => write_picture(out, &bytes),
            None => Ok(None),
        }).map(|picture| picture.map(|(name, _)| name))
    }

    /// Pre-decoded straight RGBA8 pixels `(w, h, pixels)` embedded once under
    /// `key` as a deflated RGB Image XObject (+ Gray SMask when translucent),
    /// without invoking any image decoder (safe with `default-features = false`).
    pub fn rgba_picture<'a>(
        &mut self,
        page: &mut Page,
        key: u64,
        rgba: impl FnOnce() -> Option<(u32, u32, &'a [u8])>,
    ) -> io::Result<Option<String>> {
        self.register_picture(page, key, |out| match rgba() {
            Some((w, h, pixels)) if w > 0 && h > 0 => write_pixels(out, w, h, pixels, [0, 0, w, h]),
            _ => Ok(None),
        })
        .map(|picture| picture.map(|(name, _)| name))
    }

    /// Embed just the pixels intersecting the source crop. Keep fractional
    /// edges for the caller's clip so subpixel crops preserve placement.
    pub fn cropped_picture(&mut self, page: &mut Page, key: u64, bytes: &[u8], crop: [i32; 4]) -> io::Result<Option<(String, [f64; 4])>> {
        self.register_picture(page, key, |out| {
            let Some((w, h, rgba)) = decode(bytes) else { return Ok(None) };
            let [l, t, r, b] = crop;
            let (x, right) = crop_span(w, l, r);
            let (y, bottom) = crop_span(h, t, b);
            write_pixels(out, w, h, &rgba, [x, y, right - x, bottom - y])
        })
    }

    fn register_picture(&mut self, page: &mut Page, key: u64, write: impl FnOnce(&mut Writer<W>) -> io::Result<Option<PictureObject>>) -> io::Result<Option<(String, [f64; 4])>> {
        let picture = match self.pictures.get(&key) {
            Some(picture) => *picture,
            None => {
                let picture = write(&mut self.o)?;
                self.pictures.insert(key, picture);
                picture
            }
        };
        Ok(picture.map(|picture| {
            let name = format!("Im{key}");
            page.xobjects.insert(name.clone(), picture.object);
            (name, picture.source)
        }))
    }

    /// Officina's painted items onto `page`, in layout units with y down
    /// from the top of a page `ph` points high. `doc_image` gives a
    /// document picture's bytes.
    pub fn items(&mut self, page: &mut Page, items: impl IntoIterator<Item = Item>, ph: f64, files: &dyn FontFiles, doc_image: &dyn Fn(u32) -> Option<Vec<u8>>) -> io::Result<()> {
        for it in items {
            match it {
                Item::Rect { x, y, w, h, color } => {
                    page.c.extend([Op::FillRgb(rgb(color)), Op::Rect(pt(x), ph - pt(y + h), pt(w), pt(h)), Op::Fill]);
                }
                Item::Veil { x, y, w, h, color, alpha } => {
                    let a = page.alpha(alpha, 255);
                    page.c.push(Op::Save);
                    page.c.extend(a);
                    page.c.extend([Op::FillRgb(rgb(color)), Op::Rect(pt(x), ph - pt(y + h), pt(w), pt(h)), Op::Fill, Op::Restore]);
                }
                Item::Image { image, x, y, w, h } => match self.picture(page, image as u64, || doc_image(image))? {
                    Some(n) => page.c.extend([Op::Save, Op::Transform([pt(w), 0.0, 0.0, pt(h), pt(x), ph - pt(y + h)]), Op::XObject(n), Op::Restore]),
                    None => page.c.extend([Op::FillRgb([0.85, 0.86, 0.88]), Op::Rect(pt(x), ph - pt(y + h), pt(w), pt(h)), Op::Fill]),
                },
                Item::ImageXf { source, transform, w, h, uv_rect, opacity } => {
                    if !w.is_finite()
                        || !h.is_finite()
                        || w <= 0.0
                        || h <= 0.0
                        || !transform.iter().all(|v| v.is_finite())
                        || !uv_rect.iter().all(|v| v.is_finite())
                        || !opacity.is_finite()
                    {
                        continue;
                    }
                    let op = opacity.clamp(0.0, 1.0);
                    if op <= 0.0 {
                        continue;
                    }
                    let sx = transform[0].hypot(transform[1]);
                    let sy = transform[2].hypot(transform[3]);
                    if !sx.is_finite() || !sy.is_finite() || sx <= 1e-9 || sy <= 1e-9 {
                        continue;
                    }
                    let unit_det = (transform[0] * transform[3] - transform[1] * transform[2]) / (sx * sy);
                    if !unit_det.is_finite() || unit_det.abs() < (1.0 / 4096.0) {
                        continue;
                    }
                    let u0 = f64::from(uv_rect[0]).clamp(0.0, 1.0);
                    let v0 = f64::from(uv_rect[1]).clamp(0.0, 1.0);
                    let u1 = f64::from(uv_rect[2]).clamp(u0, 1.0);
                    let v1 = f64::from(uv_rect[3]).clamp(v0, 1.0);
                    let du = (u1 - u0).max(1e-4);
                    let dv = (v1 - v0).max(1e-4);
                    let quad_ctm = [
                        pt_f(transform[0]),
                        -pt_f(transform[1]),
                        pt_f(transform[2]),
                        -pt_f(transform[3]),
                        pt_f(transform[4]),
                        ph - pt_f(transform[5]),
                    ];
                    if !quad_ctm.iter().all(|v| v.is_finite()) {
                        continue;
                    }
                    let pic = match &source {
                        officina_text::paint::ImageSource::Doc(id) => {
                            self.picture(page, u64::from(*id), || doc_image(*id))?
                        }
                        officina_text::paint::ImageSource::Inline(data) => {
                            use std::hash::{Hash, Hasher};
                            let mut hs = std::collections::hash_map::DefaultHasher::new();
                            data.bytes.hash(&mut hs);
                            let key = (1u64 << 49) | (hs.finish() & ((1u64 << 48) - 1));
                            self.picture(page, key, || Some(data.bytes.to_vec()))?
                        }
                    };
                    page.c.push(Op::Save);
                    if op < 1.0 - 1e-4 {
                        let a = page.alpha((op * 255.0).round().clamp(1.0, 255.0) as u8, 255);
                        page.c.extend(a);
                    }
                    page.c.extend([Op::Transform(quad_ctm), Op::Rect(0.0, 0.0, w, h)]);
                    match pic {
                        Some(n) => {
                            page.c.extend([
                                Op::Clip,
                                Op::EndPath,
                                Op::Transform([
                                    w / du,
                                    0.0,
                                    0.0,
                                    -h / dv,
                                    -u0 * w / du,
                                    (1.0 - v0) * h / dv,
                                ]),
                                Op::XObject(n),
                            ]);
                        }
                        None => {
                            page.c.extend([Op::FillRgb([0.85, 0.86, 0.88]), Op::Fill]);
                        }
                    }
                    page.c.push(Op::Restore);
                }
                // Comments stay out of the PDF.
                Item::Mark { .. } | Item::Change { .. } | Item::Shape { .. } => {}
                Item::Path { cmds, fill, line } => {
                    use officina_text::model::{Dash, PathCmd};
                    let p = |x: i64, y: i64| (pt(x), ph - pt(y));
                    let mut path = Vec::with_capacity(cmds.len());
                    for cm in &cmds {
                        path.push(match *cm {
                            PathCmd::Move(x, y) => {
                                let (x, y) = p(x, y);
                                Op::MoveTo(x, y)
                            }
                            PathCmd::Line(x, y) => {
                                let (x, y) = p(x, y);
                                Op::LineTo(x, y)
                            }
                            PathCmd::Cubic(a, b, cc, d, e, f) => {
                                let ((a, b), (cc, d), (e, f)) = (p(a, b), p(cc, d), p(e, f));
                                Op::CurveTo([a, b, cc, d, e, f])
                            }
                            PathCmd::Close => Op::ClosePath,
                        });
                    }
                    if let Some(f) = fill {
                        page.c.push(Op::FillRgb(rgb(f)));
                        page.c.extend(path.iter().cloned());
                        page.c.push(Op::Fill);
                    }
                    if let Some((color, width, dash)) = line {
                        let w = pt(width);
                        let pattern = match dash {
                            Dash::Solid => vec![],
                            Dash::Dot => vec![w, w],
                            Dash::Dash => vec![4.0 * w, 3.0 * w],
                            Dash::DashDot => vec![4.0 * w, 3.0 * w, w, 3.0 * w],
                            Dash::LongDash => vec![8.0 * w, 3.0 * w],
                        };
                        page.c.extend([Op::Save, Op::StrokeRgb(rgb(color)), Op::LineWidth(w), Op::Dash(pattern, 0.0)]);
                        page.c.extend(path);
                        page.c.extend([Op::Stroke, Op::Restore]);
                    }
                }
                Item::Link { x, y, w, h, uri } => page.link([pt(x), ph - pt(y + h), pt(x + w), ph - pt(y)], &uri),
                Item::Glyphs(r) => {
                    let Some(bytes) = files.face(r.face) else { continue };
                    let Some(face) = font::Face::parse(bytes) else { continue };
                    let upem = face.info.upem as f64;
                    let o = &mut self.o;
                    let fu = self.fonts_used.entry(r.face).or_insert_with(|| FontUse { obj: o.reserve(), glyphs: BTreeMap::new() });
                    page.fonts.insert(r.face);
                    let size = pt(r.size);
                    if size <= 0.0 {
                        continue;
                    }
                    let color = *self.color_faces.entry(r.face).or_insert_with(|| atrium_colr::is_color_font(bytes));
                    let c = &mut page.c;
                    c.extend([Op::BeginText, Op::Font(format!("F{}", r.face), size), Op::FillRgb(rgb(r.color))]);
                    if color {
                        c.push(Op::TextRender(3));
                    }
                    // Glyphs on the baseline in one TJ; a glyph raised or
                    // lowered starts a new one with a rise.
                    let mut k = 0;
                    while k < r.glyphs.len() {
                        let dy = r.glyphs[k].dy;
                        c.push(Op::Rise(-pt(dy)));
                        // Turned runs (a turned shape's words): the matrix
                        // turns, the pen starts along the turned baseline
                        // (y flips: the page's y is up).
                        let [ta, tb, tc, td] = r.turn.unwrap_or([1.0, 0.0, 0.0, 1.0]);
                        let gx = r.glyphs[k].x as f64;
                        let (sx, sy) = (r.x as f64 + ta * gx, r.y as f64 + tb * gx);
                        c.push(Op::TextMatrix([ta, -tb, -tc, td, pt_f(sx), ph - pt_f(sy)]));
                        let x0 = r.glyphs[k].x;
                        let mut pen = 0.0f64;
                        let mut parts: Vec<TjPart> = Vec::new();
                        while k < r.glyphs.len() && r.glyphs[k].dy == dy {
                            let g = &r.glyphs[k];
                            let want = pt(g.x - x0);
                            let adj = (pen - want) * 1000.0 / size;
                            if adj.abs() >= 0.001 {
                                parts.push(TjPart::Adjust(adj));
                            }
                            match parts.last_mut() {
                                Some(TjPart::Codes(b)) => b.extend(g.id.to_be_bytes()),
                                _ => parts.push(TjPart::Codes(g.id.to_be_bytes().to_vec())),
                            }
                            pen = want + face.advance(g.id) as f64 / upem * size;
                            let t = &r.text[g.text.start as usize..g.text.end as usize];
                            if !t.is_empty() {
                                fu.glyphs.entry(g.id).or_insert_with(|| t.to_string());
                            } else {
                                fu.glyphs.entry(g.id).or_default();
                            }
                            k += 1;
                        }
                        c.push(Op::ShowArray(parts));
                    }
                    if color {
                        c.push(Op::TextRender(0));
                    }
                    c.push(Op::EndText);
                    if color {
                        // The pictures, each on its glyph's pen position.
                        let [ta, tb, tc, td] = r.turn.unwrap_or([1.0, 0.0, 0.0, 1.0]);
                        let px = size / EMOJI_PX as f64;
                        for g in &r.glyphs {
                            let e = match self.emoji.get(&(r.face, g.id)) {
                                Some(e) => *e,
                                None => {
                                    let e = write_emoji(&mut self.o, bytes, g.id)?;
                                    self.emoji.insert((r.face, g.id), e);
                                    e
                                }
                            };
                            let Some(e) = e else { continue };
                            let n = format!("Em{}_{}", r.face, g.id);
                            page.xobjects.insert(n.clone(), e.obj);
                            let gx = g.x as f64;
                            let (sx, sy) = (r.x as f64 + ta * gx, r.y as f64 + tb * gx);
                            page.c.extend([
                                Op::Save,
                                Op::Transform([ta, -tb, -tc, td, pt_f(sx), ph - pt_f(sy)]),
                                Op::Transform([e.w as f64 * px, 0.0, 0.0, e.h as f64 * px, e.left as f64 * px, (e.top as f64 - e.h as f64) * px - pt(g.dy)]),
                                Op::XObject(n),
                                Op::Restore,
                            ]);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Reserves a PDF indirect object reference for a future page so internal
    /// `/Dest` links can target pages before they are written.
    pub fn reserve_page(&mut self) -> Ref {
        self.o.reserve()
    }

    /// Writes `page`, `pw` × `ph` points.
    pub fn end_page(&mut self, page: Page, pw: f64, ph: f64) -> io::Result<()> {
        let obj = self.o.reserve();
        self.end_page_with_ref(obj, page, pw, ph)
    }

    /// Writes `page` (`pw` × `ph` points) using a pre-reserved page object [`Ref`].
    pub fn end_page_with_ref(&mut self, obj: Ref, page: Page, pw: f64, ph: f64) -> io::Result<()> {
        let Page { c, segments, annots, fonts, xobjects, gstates, tagged_mcids } = page;
        let stream_bytes = if segments.is_empty() {
            write_ops(&c)
        } else {
            let mut buf = Vec::new();
            for seg in &segments {
                match seg {
                    ContentSegment::Plain(ops) => buf.extend(write_ops(ops)),
                    ContentSegment::Artifact(ops) => {
                        buf.extend(b"/Artifact BMC\n");
                        buf.extend(write_ops(ops));
                        buf.extend(b"EMC\n");
                    }
                    ContentSegment::Marked { tag, mcid, ops } => {
                        buf.extend(format!("/{tag} <</MCID {mcid}>> BDC\n").bytes());
                        buf.extend(write_ops(ops));
                        buf.extend(b"EMC\n");
                    }
                }
            }
            if !c.is_empty() {
                buf.extend(write_ops(&c));
            }
            buf
        };
        let content = self.o.reserve();
        self.o.stream(content, Dict::new(), &stream_bytes, true)?;
        let mut res = Dict::new();
        if !fonts.is_empty() {
            let mut f = Dict::new();
            for face in &fonts {
                f.insert(&format!("F{face}"), reference(self.fonts_used[face].obj));
            }
            res.insert("Font", Object::Dict(f));
        }
        let named = |m: BTreeMap<String, Object>| {
            let mut d = Dict::new();
            for (k, v) in m {
                d.insert(&k, v);
            }
            Object::Dict(d)
        };
        if !xobjects.is_empty() {
            res.insert("XObject", named(xobjects.into_iter().map(|(k, r)| (k, reference(r))).collect()));
        }
        if !gstates.is_empty() {
            res.insert("ExtGState", named(gstates));
        }
        let link_count = annots
            .iter()
            .filter(|a| match a {
                Object::Dict(d) => matches!(d.get("Subtype"), Some(Object::Name(n)) if n.as_bytes() == b"Link"),
                _ => false,
            })
            .count();
        self.stats.links += link_count;
        let mut p = dict([
            ("Type", name("Page")),
            ("Parent", reference(self.tree)),
            ("MediaBox", nums(&[0.0, 0.0, pw, ph])),
            ("Resources", Object::Dict(res)),
            ("Contents", reference(content)),
        ]);
        if !tagged_mcids.is_empty() {
            p.insert("StructParents", int(self.kids.len() as i64));
            p.insert("Tabs", name("S"));
        }
        if !annots.is_empty() {
            p.insert("Annots", Object::Array(annots));
        }
        self.o.obj(obj, &Object::Dict(p))?;
        self.kids.push(obj);
        self.stats.pages += 1;
        Ok(())
    }

    pub fn finish(self, files: &dyn FontFiles, title: &str, creator: &str) -> io::Result<(W, Stats)> {
        self.finish_with(files, &FinishMeta { title, creator, ..Default::default() })
    }

    pub fn finish_with(mut self, files: &dyn FontFiles, meta: &FinishMeta<'_>) -> io::Result<(W, Stats)> {
        let o = &mut self.o;
        for (&face, fu) in &self.fonts_used {
            let bytes = files.face(face).expect("parsed before");
            let f = font::Face::parse(bytes).expect("parsed before");
            let used: BTreeSet<u16> = fu.glyphs.keys().copied().collect();
            let sub = f.subset(&used);
            let scale = 1000.0 / f.info.upem as f64;
            let s = |v: i16| v as f64 * scale;
            let (file, desc, cid, uni) = (o.reserve(), o.reserve(), o.reserve(), o.reserve());
            o.stream(file, dict([("Length1", int(sub.len() as i64))]), &sub, true)?;
            // A subset's name: six letters from the face and its glyphs, then the face.
            let tag: String = {
                let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ face as u64;
                for g in &used {
                    h = (h ^ *g as u64).wrapping_mul(0x100_0000_01b3);
                }
                (0..6).map(|k| (b'A' + ((h >> (k * 5)) % 26) as u8) as char).collect()
            };
            let base = name(&format!("{tag}+OfficinaFace{face}"));
            let [x0, y0, x1, y1] = f.info.bbox;
            let flags = 4 | if f.info.italic_angle != 0 { 64 } else { 0 };
            let angle = (f.info.italic_angle >> 16) as f64 + (f.info.italic_angle & 0xffff) as f64 / 65536.0;
            o.obj(desc, &Object::Dict(dict([
                ("Type", name("FontDescriptor")),
                ("FontName", base.clone()),
                ("Flags", int(flags)),
                ("FontBBox", nums(&[s(x0), s(y0), s(x1), s(y1)])),
                ("ItalicAngle", real(angle)),
                ("Ascent", real(s(f.info.ascent))),
                ("Descent", real(s(f.info.descent))),
                ("CapHeight", real(s(f.info.ascent))),
                ("StemV", int(80)),
                ("FontFile2", reference(file)),
            ])))?;
            let mut w = Vec::new();
            for g in &used {
                w.push(int(*g as i64));
                w.push(array([real(f.advance(*g) as f64 * scale)]));
            }
            o.obj(cid, &Object::Dict(dict([
                ("Type", name("Font")),
                ("Subtype", name("CIDFontType2")),
                ("BaseFont", base.clone()),
                ("CIDSystemInfo", Object::Dict(dict([("Registry", Object::String(b"Adobe"[..].into())), ("Ordering", Object::String(b"Identity"[..].into())), ("Supplement", int(0))]))),
                ("FontDescriptor", reference(desc)),
                ("CIDToGIDMap", name("Identity")),
                ("DW", int(1000)),
                ("W", Object::Array(w)),
            ])))?;
            o.stream(uni, Dict::new(), &folium_font::cmap::write_to_unicode(&fu.glyphs), true)?;
            o.obj(fu.obj, &Object::Dict(dict([
                ("Type", name("Font")),
                ("Subtype", name("Type0")),
                ("BaseFont", base),
                ("Encoding", name("Identity-H")),
                ("DescendantFonts", array([reference(cid)])),
                ("ToUnicode", reference(uni)),
            ])))?;
        }
        self.stats.fonts = self.fonts_used.len();
        self.stats.images = self.pictures.values().filter(|v| v.is_some()).count();

        o.obj(self.tree, &Object::Dict(dict([("Type", name("Pages")), ("Kids", array(self.kids.iter().map(|k| reference(*k)))), ("Count", int(self.kids.len() as i64))])))?;
        let mut cat = dict([("Type", name("Catalog")), ("Pages", reference(self.tree))]);
        if !meta.lang.is_empty() {
            cat.insert("Lang", text_string(meta.lang));
        } else if meta.tagged || meta.pdfa_2b {
            cat.insert("Lang", text_string("en"));
        }
        if !meta.outlines.is_empty() {
            let ol_ref = write_outlines(o, &self.kids, meta.outlines)?;
            cat.insert("Outlines", reference(ol_ref));
            cat.insert("PageMode", name("UseOutlines"));
        }
        if meta.tagged {
            let st_ref = write_struct_tree(o, &self.kids, meta.tags)?;
            cat.insert("MarkInfo", Object::Dict(dict([("Marked", Object::Bool(true))])));
            cat.insert("StructTreeRoot", reference(st_ref));
        }
        if meta.pdfa_2b {
            let icc_ref = o.reserve();
            let icc = srgb_icc_v2_profile();
            o.stream(icc_ref, dict([("N", int(3))]), &icc, true)?;
            let oi = Object::Dict(dict([
                ("Type", name("OutputIntent")),
                ("S", name("GTS_PDFA1")),
                ("OutputConditionIdentifier", Object::String(b"sRGB IEC61966-2.1"[..].into())),
                ("Info", Object::String(b"sRGB IEC61966-2.1"[..].into())),
                ("RegistryName", Object::String(b"http://www.color.org"[..].into())),
                ("DestOutputProfile", reference(icc_ref)),
            ]));
            cat.insert("OutputIntents", array([oi]));
            let meta_ref = o.reserve();
            let xmp = pdfa_xmp(meta);
            o.stream(meta_ref, dict([("Type", name("Metadata")), ("Subtype", name("XML"))]), xmp.as_bytes(), false)?;
            cat.insert("Metadata", reference(meta_ref));
        }
        o.obj(self.catalog, &Object::Dict(cat))?;
        let mut inf = dict([("Producer", Object::String(b"Officina"[..].into())), ("Creator", Object::String(meta.creator.as_bytes().into()))]);
        if !meta.title.is_empty() {
            inf.insert("Title", text_string(meta.title));
        }
        if !meta.author.is_empty() {
            inf.insert("Author", text_string(meta.author));
        }
        if !meta.subject.is_empty() {
            inf.insert("Subject", text_string(meta.subject));
        }
        if !meta.keywords.is_empty() {
            inf.insert("Keywords", text_string(meta.keywords));
        }
        o.obj(self.info, &Object::Dict(inf))?;
        let (w, bytes) = self.o.finish(self.catalog, Some(self.info))?;
        self.stats.bytes = bytes;
        Ok((w, self.stats))
    }
}

#[derive(Default)]
pub(crate) struct FinishMeta<'a> {
    pub title: &'a str,
    pub creator: &'a str,
    pub author: &'a str,
    pub subject: &'a str,
    pub keywords: &'a str,
    pub lang: &'a str,
    pub outlines: &'a [OutlineEntry],
    pub tags: &'a [TagEntry],
    pub tagged: bool,
    pub pdfa_2b: bool,
}

fn write_outlines<W: Write>(o: &mut Writer<W>, kids: &[Ref], entries: &[OutlineEntry]) -> io::Result<Ref> {
    let root = o.reserve();
    let n = entries.len();
    let refs: Vec<Ref> = (0..n).map(|_| o.reserve()).collect();
    // Build parent + children relationships from heading levels.
    let mut parent = vec![root; n];
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut top_children: Vec<usize> = Vec::new();
    let mut stack: Vec<(u8, usize)> = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        while let Some(&(lvl, _)) = stack.last() {
            if lvl < e.level {
                break;
            }
            stack.pop();
        }
        if let Some(&(_, pidx)) = stack.last() {
            parent[i] = refs[pidx];
            children[pidx].push(i);
        } else {
            top_children.push(i);
        }
        stack.push((e.level, i));
    }

    // Map each item to its prev/next sibling.
    let mut prev_of = vec![None; n];
    let mut next_of = vec![None; n];
    let link_siblings = |sibs: &[usize], prev_of: &mut [Option<Ref>], next_of: &mut [Option<Ref>]| {
        for (pos, &idx) in sibs.iter().enumerate() {
            if pos > 0 {
                prev_of[idx] = Some(refs[sibs[pos - 1]]);
            }
            if pos + 1 < sibs.len() {
                next_of[idx] = Some(refs[sibs[pos + 1]]);
            }
        }
    };
    link_siblings(&top_children, &mut prev_of, &mut next_of);
    for ch in &children {
        link_siblings(ch, &mut prev_of, &mut next_of);
    }

    for (i, e) in entries.iter().enumerate() {
        let page_ref = kids.get(e.page_idx).copied().unwrap_or(kids[0]);
        let mut d = dict([
            ("Title", text_string(&e.title)),
            ("Parent", reference(parent[i])),
            ("Dest", Object::Array(vec![reference(page_ref), name("XYZ"), int(0), real(e.y_pt), Object::Null])),
        ]);
        if let Some(pr) = prev_of[i] {
            d.insert("Prev", reference(pr));
        }
        if let Some(nx) = next_of[i] {
            d.insert("Next", reference(nx));
        }
        if !children[i].is_empty() {
            d.insert("First", reference(refs[children[i][0]]));
            d.insert("Last", reference(refs[*children[i].last().unwrap()]));
            d.insert("Count", int(children[i].len() as i64));
        }
        o.obj(refs[i], &Object::Dict(d))?;
    }

    let mut rd = dict([
        ("Type", name("Outlines")),
        ("Count", int(n as i64)),
    ]);
    if let Some(&first) = top_children.first() {
        rd.insert("First", reference(refs[first]));
    }
    if let Some(&last) = top_children.last() {
        rd.insert("Last", reference(refs[last]));
    }
    o.obj(root, &Object::Dict(rd))?;
    Ok(root)
}

fn write_struct_tree<W: Write>(o: &mut Writer<W>, kids: &[Ref], tags: &[TagEntry]) -> io::Result<Ref> {
    let root = o.reserve();
    let doc_elem = o.reserve();
    let parent_tree = o.reserve();
    let elem_refs: Vec<Ref> = (0..tags.len()).map(|_| o.reserve()).collect();
    let mut per_page: Vec<Vec<Object>> = vec![Vec::new(); kids.len()];

    for (i, t) in tags.iter().enumerate() {
        let page_ref = kids.get(t.page_idx).copied().unwrap_or(kids[0]);
        let mut d = dict([
            ("Type", name("StructElem")),
            ("S", name(&t.tag)),
            ("P", reference(doc_elem)),
            ("Pg", reference(page_ref)),
            ("K", int(t.mcid as i64)),
        ]);
        if let Some(alt) = &t.alt {
            d.insert("Alt", text_string(alt));
        }
        o.obj(elem_refs[i], &Object::Dict(d))?;
        if let Some(arr) = per_page.get_mut(t.page_idx) {
            arr.push(reference(elem_refs[i]));
        }
    }

    let mut nums_arr = Vec::with_capacity(per_page.len() * 2);
    for (pi, arr) in per_page.into_iter().enumerate() {
        nums_arr.push(int(pi as i64));
        nums_arr.push(Object::Array(arr));
    }
    o.obj(parent_tree, &Object::Dict(dict([("Nums", Object::Array(nums_arr))])))?;
    o.obj(doc_elem, &Object::Dict(dict([
        ("Type", name("StructElem")),
        ("S", name("Document")),
        ("P", reference(root)),
        ("K", Object::Array(elem_refs.into_iter().map(reference).collect())),
    ])))?;
    o.obj(root, &Object::Dict(dict([
        ("Type", name("StructTreeRoot")),
        ("K", reference(doc_elem)),
        ("ParentTree", reference(parent_tree)),
        ("ParentTreeNextKey", int(kids.len() as i64)),
    ])))?;
    Ok(root)
}

fn xmp_esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if !c.is_control() => out.push(c),
            _ => {}
        }
    }
    out
}

fn pdfa_xmp(meta: &FinishMeta<'_>) -> String {
    let title = xmp_esc(meta.title);
    let author = xmp_esc(meta.author);
    let subject = xmp_esc(meta.subject);
    let keywords = xmp_esc(meta.keywords);
    let creator = xmp_esc(meta.creator);
    format!(
        r#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about="" xmlns:pdfaid="http://www.aiim.org/pdfa/ns/id/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:pdf="http://ns.adobe.com/pdf/1.3/" xmlns:xmp="http://ns.adobe.com/xap/1.0/">
   <pdfaid:part>2</pdfaid:part>
   <pdfaid:conformance>B</pdfaid:conformance>
   <dc:title><rdf:Alt><rdf:li xml:lang="x-default">{title}</rdf:li></rdf:Alt></dc:title>
   <dc:creator><rdf:Seq><rdf:li>{author}</rdf:li></rdf:Seq></dc:creator>
   <dc:description><rdf:Alt><rdf:li xml:lang="x-default">{subject}</rdf:li></rdf:Alt></dc:description>
   <pdf:Keywords>{keywords}</pdf:Keywords>
   <pdf:Producer>Officina</pdf:Producer>
   <xmp:CreatorTool>{creator}</xmp:CreatorTool>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#
    )
}

/// Minimal valid ICC v2.1 sRGB profile (D50 PCS whitepoint, sRGB primaries & gamma 2.2 TRCs).
fn srgb_icc_v2_profile() -> Vec<u8> {
    let mut tags: Vec<(&[u8; 4], Vec<u8>)> = Vec::new();
    // 'desc' tag (textDescriptionType)
    let mut desc = vec![b'd', b'e', b's', b'c', 0, 0, 0, 0];
    let text = b"sRGB IEC61966-2.1\0";
    desc.extend_from_slice(&(text.len() as u32).to_be_bytes());
    desc.extend_from_slice(text);
    desc.resize(desc.len() + 75, 0);
    tags.push((b"desc", desc));

    // 'cprt' tag (textType)
    let mut cprt = vec![b't', b'e', b'x', b't', 0, 0, 0, 0];
    cprt.extend_from_slice(b"Public Domain\0");
    tags.push((b"cprt", cprt));

    // Helper for 'XYZ ' tag (s15Fixed16Number triplets)
    let xyz = |x: f64, y: f64, z: f64| -> Vec<u8> {
        let mut v = vec![b'X', b'Y', b'Z', b' ', 0, 0, 0, 0];
        for val in [x, y, z] {
            let fixed = (val * 65536.0).round() as i32;
            v.extend_from_slice(&fixed.to_be_bytes());
        }
        v
    };
    tags.push((b"wtpt", xyz(0.95045, 1.00000, 1.08905)));
    tags.push((b"rXYZ", xyz(0.43607, 0.22249, 0.01392)));
    tags.push((b"gXYZ", xyz(0.38515, 0.71687, 0.09708)));
    tags.push((b"bXYZ", xyz(0.14307, 0.06061, 0.71410)));

    // 'curv' tag: gamma 2.2 (u8Fixed8Number 2.2 = 0x0233)
    let mut curv = vec![b'c', b'u', b'r', b'v', 0, 0, 0, 0];
    curv.extend_from_slice(&1u32.to_be_bytes());
    curv.extend_from_slice(&0x0233u16.to_be_bytes());
    tags.push((b"rTRC", curv.clone()));
    tags.push((b"gTRC", curv.clone()));
    tags.push((b"bTRC", curv));

    let tag_count = tags.len();
    let header_and_table = 128 + 4 + tag_count * 12;
    let mut body = Vec::new();
    let mut table = Vec::with_capacity(4 + tag_count * 12);
    table.extend_from_slice(&(tag_count as u32).to_be_bytes());
    for (sig, payload) in &tags {
        let off = header_and_table + body.len();
        table.extend_from_slice(*sig);
        table.extend_from_slice(&(off as u32).to_be_bytes());
        table.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        body.extend_from_slice(payload);
        while body.len() % 4 != 0 {
            body.push(0);
        }
    }
    let total = 128 + table.len() + body.len();
    let mut out = vec![0u8; 128];
    out[0..4].copy_from_slice(&(total as u32).to_be_bytes());
    out[4..8].copy_from_slice(b"ATRM");
    out[8..12].copy_from_slice(&[0x02, 0x10, 0x00, 0x00]); // v2.1.0
    out[12..16].copy_from_slice(b"mntr");
    out[16..20].copy_from_slice(b"RGB ");
    out[20..24].copy_from_slice(b"XYZ ");
    out[36..40].copy_from_slice(b"acsp");
    out[40..44].copy_from_slice(b"APPL");
    // PCS illuminant D50 (0.9642, 1.0, 0.8249)
    out[68..72].copy_from_slice(&((0.9642f64 * 65536.0).round() as i32).to_be_bytes());
    out[72..76].copy_from_slice(&65536i32.to_be_bytes());
    out[76..80].copy_from_slice(&((0.8249f64 * 65536.0).round() as i32).to_be_bytes());
    out.extend_from_slice(&table);
    out.extend_from_slice(&body);
    out
}

/// Colour glyph `gid` of `face` as an image XObject (RGB with a soft mask);
/// None when the face has no colour version of it.
fn write_emoji<W: Write>(o: &mut Writer<W>, face: &[u8], gid: u16) -> io::Result<Option<Emoji>> {
    let Some(bm) = atrium_colr::render(face, gid as u32, EMOJI_PX, [0.0, 0.0, 0.0, 1.0]) else { return Ok(None) };
    let (w, h) = (bm.width, bm.height);
    let mut rgb = Vec::with_capacity((w * h * 3) as usize);
    let mut alpha = Vec::with_capacity((w * h) as usize);
    for p in bm.rgba.chunks_exact(4) {
        rgb.extend_from_slice(&p[..3]);
        alpha.push(p[3]);
    }
    let head = |cs: &str| dict([("Type", name("XObject")), ("Subtype", name("Image")), ("Width", int(w as i64)), ("Height", int(h as i64)), ("ColorSpace", name(cs)), ("BitsPerComponent", int(8))]);
    let m = o.reserve();
    o.stream(m, head("DeviceGray"), &alpha, true)?;
    let mut d = head("DeviceRGB");
    d.insert("SMask", reference(m));
    let n = o.reserve();
    o.stream(n, d, &rgb, true)?;
    Ok(Some(Emoji { obj: n, w, h, left: bm.left, top: bm.top }))
}

/// `bytes` decoded at their natural size: by the app's installed decoder
/// (officina_text::picture), else here when built with `local-decode`.
fn decode(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if let Some(d) = officina_text::picture::decoder() {
        return d.decode(bytes, None).map(|p| (p.width, p.height, p.rgba));
    }
    #[cfg(feature = "local-decode")]
    {
        use navigator_image::image::{decode_unaddressed, Ceilings};
        decode_unaddressed(bytes, Ceilings::default()).ok().map(|p| (p.width, p.height, p.rgba))
    }
    #[cfg(not(feature = "local-decode"))]
    None
}

/// A picture's bytes as an image XObject (JPEG as it is, anything else
/// decoded and deflated); None when they can't be read.
fn write_picture<W: Write>(o: &mut Writer<W>, bytes: &[u8]) -> io::Result<Option<PictureObject>> {
    if let Some((w, h, comps)) = jpeg_info(bytes) {
        let n = o.reserve();
        let mut d = image_head(w, h, if comps == 1 { "DeviceGray" } else { "DeviceRGB" });
        d.insert("Filter", name("DCTDecode"));
        o.stream(n, d, bytes, false)?;
        return Ok(Some(PictureObject { object: n, source: [0.0, 0.0, 1.0, 1.0] }));
    }
    let Some((w, h, rgba)) = decode(bytes) else { return Ok(None) };
    write_pixels(o, w, h, &rgba, [0, 0, w, h])
}

/// Pixel edges enclosing the requested interval, clamped to the source.
fn crop_span(size: u32, start: i32, end: i32) -> (u32, u32) {
    let size = i64::from(size);
    let scale = 100_000i64;
    let first = i64::from(start).clamp(0, scale) * size / scale;
    let last = ((scale - i64::from(end).clamp(0, scale)) * size + scale - 1) / scale;
    (first as u32, last.max(first) as u32)
}

fn image_head(w: u32, h: u32, cs: &str) -> Dict {
    dict([("Type", name("XObject")), ("Subtype", name("Image")), ("Width", int(w as i64)),
        ("Height", int(h as i64)), ("ColorSpace", name(cs)), ("BitsPerComponent", int(8))])
}

fn write_pixels<W: Write>(o: &mut Writer<W>, source_w: u32, source_h: u32, rgba: &[u8], region: [u32; 4]) -> io::Result<Option<PictureObject>> {
    let [x, y, w, h] = region;
    if source_w == 0 || source_h == 0 || w == 0 || h == 0 {
        return Ok(None);
    }
    if x.checked_add(w).is_none_or(|r| r > source_w) || y.checked_add(h).is_none_or(|b| b > source_h) {
        return Ok(None);
    }
    let Some(stride) = (source_w as usize).checked_mul(4) else {
        return Ok(None);
    };
    let Some(expected) = stride.checked_mul(source_h as usize) else {
        return Ok(None);
    };
    if rgba.len() < expected {
        return Ok(None);
    }
    let Some(count) = (w as usize).checked_mul(h as usize) else {
        return Ok(None);
    };
    let Some(rgb_len) = count.checked_mul(3) else {
        return Ok(None);
    };
    let mut rgb = Vec::with_capacity(rgb_len);
    let mut alpha = Vec::with_capacity(count);
    let start = x as usize * 4;
    let end = start + w as usize * 4;
    for row in rgba.chunks_exact(stride).skip(y as usize).take(h as usize) {
        for p in row[start..end].chunks_exact(4) {
            rgb.extend_from_slice(&p[..3]);
            alpha.push(p[3]);
        }
    }
    let mut d = image_head(w, h, "DeviceRGB");
    if alpha.iter().any(|&a| a != 255) {
        let m = o.reserve();
        o.stream(m, image_head(w, h, "DeviceGray"), &alpha, true)?;
        d.insert("SMask", reference(m));
    }
    let n = o.reserve();
    o.stream(n, d, &rgb, true)?;
    let source = [
        f64::from(x) / f64::from(source_w), f64::from(y) / f64::from(source_h),
        f64::from(w) / f64::from(source_w), f64::from(h) / f64::from(source_h),
    ];
    Ok(Some(PictureObject { object: n, source }))
}


#[cfg(test)]
mod picture_tests {
    use super::crop_span;

    #[test]
    fn crop_retains_only_pixels_intersecting_the_requested_span() {
        assert_eq!(crop_span(64, 25_000, 25_000), (16, 48));
        assert_eq!(crop_span(7, 25_000, 25_000), (1, 6));
        assert_eq!(crop_span(64, -25_000, 50_000), (0, 32));
        assert_eq!(crop_span(64, 110_000, -25_000), (64, 64));
    }
}
