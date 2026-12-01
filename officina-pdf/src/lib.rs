//! PDF export (docs/spec/officina.md §7.4 "Export", §14).
//!
//! Pages come from `officina_text::paint`, the same items the screen draws.
//! The file is written page by page: a page's content stream goes out as soon
//! as it is painted, and layouts are dropped every [`CACHE_PAGES`] pages, so
//! memory stays about a page's worth however long the document is. Each face
//! is embedded once as a TrueType subset of the glyphs used (CIDs are glyph
//! ids, with a ToUnicode map so text copies and searches); each picture is
//! embedded once (JPEG as it is, anything else decoded and deflated); links
//! become URI annotations (http, https and mailto only). Colour glyphs
//! (emoji of Noto Color Emoji) are drawn as pictures, each glyph once
//! ([`EMOJI_PX`] to the em), over their text written invisibly, so the
//! text still copies and searches.

/// The TrueType subsetter, now Folium's (folium.md §5.1).
pub use folium_font::subset as font;

use std::io::{self, Write};

mod out;
pub mod diagram;
pub mod sheet;
pub mod slides;

use out::{ContentSegment, FinishMeta, OutlineEntry, Page, Pdf, TagEntry};
use officina_text::layout::{Fonts, LayoutCache, PinnedFonts};
use officina_text::lists::Numbering;
use officina_text::model::{TextDoc, OBJECT_CHAR};
use officina_text::paginate::Paginator;
use officina_text::paint::{paint_page, Item};
use officina_text::{twips, LU};

/// Layouts are dropped after this many pages (memory stays flat).
pub const CACHE_PAGES: usize = 64;

/// A colour glyph's picture: pixels to the em.
pub const EMOJI_PX: f32 = 160.0;


/// Where face files come from.
pub trait FontFiles {
    fn face(&self, face: u16) -> Option<&[u8]>;
}

impl FontFiles for PinnedFonts {
    fn face(&self, face: u16) -> Option<&[u8]> {
        // Empty when a library face's file is missing or changed.
        Some(self.face_bytes(face)).filter(|b| !b.is_empty())
    }
}

/// Document information.
#[derive(Debug, Clone, Default)]
pub struct Info {
    pub title: String,
}

/// Options controlling PDF export (bookmarks, tagged PDF, PDF/A-2b, page range).
#[derive(Debug, Clone, Default)]
pub struct ExportOptions {
    pub info: Info,
    pub author: String,
    pub subject: String,
    pub keywords: String,
    pub lang: String,
    /// Generate PDF outline/bookmarks from heading paragraphs.
    pub bookmarks: bool,
    /// Generate Tagged PDF structure tree (`/MarkInfo`, `/StructTreeRoot`, `BDC`/`EMC`, `/Alt`).
    pub tagged: bool,
    /// Generate PDF/A-2b compliant metadata (`/Metadata` XMP + `/OutputIntents` sRGB ICC).
    pub pdfa_2b: bool,
    /// Optional 1-based sorted page numbers to include (all pages if `None`).
    pub page_range: Option<Vec<usize>>,
}

/// Parses a page-range specification like `"1-3, 5, 8-10"` against `total_pages`
/// into sorted unique 1-based page numbers.
pub fn parse_page_range(spec: &str, total_pages: usize) -> Result<Vec<usize>, &'static str> {
    if total_pages == 0 {
        return Err("document has no pages");
    }
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Ok((1..=total_pages).collect());
    }
    let mut selected = std::collections::BTreeSet::new();
    for part in trimmed.split(',').take(1024) {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        if let Some((a, b)) = p.split_once('-') {
            let start = a.trim().parse::<usize>().map_err(|_| "invalid page range start")?;
            let end = b.trim().parse::<usize>().map_err(|_| "invalid page range end")?;
            if start == 0 || end == 0 || start > end || end > total_pages {
                return Err("page range out of bounds");
            }
            for n in start..=end {
                selected.insert(n);
            }
        } else {
            let n = p.parse::<usize>().map_err(|_| "invalid page number")?;
            if n == 0 || n > total_pages {
                return Err("page number out of bounds");
            }
            selected.insert(n);
        }
    }
    if selected.is_empty() {
        return Err("no pages selected");
    }
    Ok(selected.into_iter().collect())
}

/// What an export wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    pub pages: usize,
    pub fonts: usize,
    pub images: usize,
    pub links: usize,
    pub bytes: u64,
}


/// Layout units to points.
fn pt(v: i64) -> f64 {
    v as f64 / LU as f64
}

/// Fractional layout units to points.
fn pt_f(v: f64) -> f64 {
    v / LU as f64
}

fn rgb(c: u32) -> [f64; 3] {
    let f = |s: u32| ((c >> s) & 0xff) as f64 / 255.0;
    [f(16), f(8), f(0)]
}

fn uri_ok(u: &str) -> bool {
    let l = u.to_ascii_lowercase();
    (l.starts_with("https://") || l.starts_with("http://") || l.starts_with("mailto:")) && u.len() <= 2048 && u.chars().all(|c| (' '..='~').contains(&c))
}

/// The JPEG's (width, height, components) when it can go in as it is.
fn jpeg_info(b: &[u8]) -> Option<(u32, u32, u8)> {
    if !b.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut i = 2;
    while i + 4 <= b.len() {
        if b[i] != 0xFF {
            return None;
        }
        let m = b[i + 1];
        if m == 0xFF {
            i += 1;
            continue;
        }
        let len = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
        // Baseline, extended and progressive Huffman frames.
        if matches!(m, 0xC0 | 0xC1 | 0xC2) {
            let s = b.get(i + 4..i + 10)?;
            let (h, w, c) = (u16::from_be_bytes([s[1], s[2]]) as u32, u16::from_be_bytes([s[3], s[4]]) as u32, s[5]);
            return (w > 0 && h > 0 && (c == 1 || c == 3)).then_some((w, h, c));
        }
        if (0xC3..=0xCF).contains(&m) && m != 0xC4 && m != 0xC8 && m != 0xCC {
            return None;
        }
        i += 2 + len;
    }
    None
}

/// Writes `doc` as PDF to `out`, calling `progress(done, total)` after each page.
pub fn export<W: Write>(doc: &TextDoc, fonts: &dyn Fonts, files: &dyn FontFiles, info: &Info, out: W, progress: &mut dyn FnMut(usize, usize)) -> io::Result<(W, Stats)> {
    let opts = ExportOptions {
        info: info.clone(),
        author: doc.props.author.clone(),
        subject: doc.props.subject.clone(),
        keywords: doc.props.keywords.clone(),
        bookmarks: true,
        ..Default::default()
    };
    export_with(doc, fonts, files, &opts, out, progress)
}

/// Writes `doc` as PDF with full [`ExportOptions`] (bookmarks, Tagged PDF, PDF/A-2b, page range).
pub fn export_with<W: Write>(doc: &TextDoc, fonts: &dyn Fonts, files: &dyn FontFiles, opts: &ExportOptions, out: W, progress: &mut dyn FnMut(usize, usize)) -> io::Result<(W, Stats)> {
    // Pagination first: `{pages}` needs the count.
    let mut cache = LayoutCache::default();
    let mut pager = Paginator::new(doc);
    while !pager.run(doc, &mut cache, fonts, CACHE_PAGES) {
        cache = LayoutCache::default();
    }
    let pages = pager.pages().to_vec();
    let col_w = pager.width();
    drop(pager);
    let numbering = Numbering::build(doc);
    let total = pages.len();
    let pages_text = total.to_string();

    // Filter selected 0-based page indices.
    let indices: Vec<usize> = match &opts.page_range {
        Some(list) => list
            .iter()
            .filter_map(|&n| n.checked_sub(1).filter(|&idx| idx < total))
            .collect(),
        None => (0..total).collect(),
    };
    let out_total = indices.len().max(1);

    // Map each image id to its alt text if present on any run.
    let mut image_alts: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
    if opts.tagged {
        for blk in doc.blocks.iter() {
            if let Some(p) = blk.as_para() {
                for (_, _, a) in p.spans() {
                    let at = doc.attrs.get(a);
                    if let (Some(obj), Some(alt)) = (at.object, &at.alt) {
                        if !obj.shape && !alt.trim().is_empty() {
                            image_alts.entry(obj.image).or_insert_with(|| alt.to_string());
                        }
                    }
                }
            }
        }
    }

    let mut outlines: Vec<OutlineEntry> = Vec::new();
    let mut all_tags: Vec<TagEntry> = Vec::new();
    let mut pdf = Pdf::new(out)?;
    let image = |i: u32| doc.images.get(i).map(|d| d.bytes.to_vec());

    for (out_idx, &i) in indices.iter().enumerate() {
        let pg = &pages[i];
        // Each page its own size (a section may have its own).
        let (pw, ph) = (pt(twips(pg.setup.width as i64)), pt(twips(pg.setup.height as i64)));
        let top_margin = twips(pg.setup.margin_top as i64);
        if out_idx % CACHE_PAGES == 0 {
            cache = LayoutCache::default();
        }

        // Heading ranges & bookmarks on this page.
        let mut heading_bands: Vec<(i64, i64, u8)> = Vec::new();
        for sl in &pg.slices {
            if let Some(p) = doc.para(sl.block) {
                let (pf, _) = doc.styles.para_format(p.style, &p.props);
                if let Some(lvl) = pf.outline_level.filter(|&l| (1..=9).contains(&l)) {
                    let y_lu = top_margin + sl.y;
                    let approx_h = (sl.lines.len().max(1) as i64) * 16 * LU;
                    heading_bands.push((y_lu - 4 * LU, y_lu + approx_h, lvl));
                    if opts.bookmarks && sl.lines.start == 0 {
                        let title: String = p.text.chars().filter(|&c| !c.is_control() && c != OBJECT_CHAR).collect();
                        let title = title.trim().to_string();
                        if !title.is_empty() {
                            let y_pt = (ph - pt(y_lu)).clamp(0.0, ph);
                            outlines.push(OutlineEntry { level: lvl, title, page_idx: out_idx, y_pt });
                        }
                    }
                }
            }
        }

        let items = paint_page(doc, &pages, i, col_w, &mut cache, fonts, &numbering, &pages_text);
        let mut page = Page::default();
        if !opts.tagged {
            pdf.items(&mut page, items, ph, files, &image)?;
        } else {
            let tag_for_item = |it: &Item| -> (&'static str, Option<String>) {
                let item_y = match it {
                    Item::Glyphs(r) => Some(r.y),
                    Item::Rect { y, .. } => Some(*y),
                    Item::Image { image: id, .. } => return ("Figure", image_alts.get(id).cloned()),
                    _ => None,
                };
                if let Some(y) = item_y {
                    if let Some(&(_, _, lvl)) = heading_bands.iter().find(|&&(lo, hi, _)| y >= lo && y <= hi) {
                        let tag = match lvl {
                            1 => "H1",
                            2 => "H2",
                            3 => "H3",
                            4 => "H4",
                            5 => "H5",
                            _ => "H6",
                        };
                        return (tag, None);
                    }
                }
                ("P", None)
            };

            let mut cur_tag: Option<(&'static str, Option<String>)> = None;
            let mut batch: Vec<Item> = Vec::new();
            let mut mcid_counter = 0u32;
            let mut flush_batch = |pdf: &mut Pdf<W>,
                               page: &mut Page,
                               batch: &mut Vec<Item>,
                               tag: (&'static str, Option<String>),
                               mcid_counter: &mut u32|
             -> io::Result<()> {
                if batch.is_empty() {
                    return Ok(());
                }
                let start_len = page.c.len();
                let drained: Vec<Item> = std::mem::take(batch);
                pdf.items(page, drained, ph, files, &image)?;
                let ops = page.c.split_off(start_len);
                if !ops.is_empty() {
                    let mcid = *mcid_counter;
                    *mcid_counter += 1;
                    page.segments.push(ContentSegment::Marked {
                        tag: tag.0.to_string(),
                        mcid,
                        ops,
                    });
                    page.tagged_mcids.push((mcid, tag.0.to_string(), tag.1.clone()));
                    all_tags.push(TagEntry {
                        tag: tag.0.to_string(),
                        page_idx: out_idx,
                        mcid,
                        alt: tag.1,
                    });
                }
                Ok(())
            };

            for it in items {
                let t = tag_for_item(&it);
                if let Some(ct) = &cur_tag {
                    if ct.0 != t.0 || ct.0 == "Figure" {
                        let prev = cur_tag.take().unwrap();
                        flush_batch(&mut pdf, &mut page, &mut batch, prev, &mut mcid_counter)?;
                    }
                }
                if cur_tag.is_none() {
                    cur_tag = Some(t);
                }
                batch.push(it);
            }
            if let Some(prev) = cur_tag.take() {
                flush_batch(&mut pdf, &mut page, &mut batch, prev, &mut mcid_counter)?;
            }
        }
        pdf.end_page(page, pw, ph)?;
        progress(out_idx + 1, out_total);
    }

    let title = if opts.info.title.is_empty() { &doc.props.title } else { &opts.info.title };
    let author = if opts.author.is_empty() { &doc.props.author } else { &opts.author };
    let subject = if opts.subject.is_empty() { &doc.props.subject } else { &opts.subject };
    let keywords = if opts.keywords.is_empty() { &doc.props.keywords } else { &opts.keywords };
    pdf.finish_with(
        files,
        &FinishMeta {
            title,
            creator: "Atrium Write",
            author,
            subject,
            keywords,
            lang: &opts.lang,
            outlines: &outlines,
            tags: &all_tags,
            tagged: opts.tagged,
            pdfa_2b: opts.pdfa_2b,
        },
    )
}

/// Pages another program painted, written through the same writer as
/// Officina's (faces subset once, pictures once, links kept): the
/// Navigator's page printed (navigator-ui.md "Printing"). Items are in
/// layout units ([`officina_text::LU`] to the point), y down from the
/// page's top; each page may be clipped to a rectangle, so what a page
/// cut through doesn't spill into the margins.
pub struct Painted<W: Write> {
    pdf: Pdf<W>,
}

impl<W: Write> Painted<W> {
    pub fn new(out: W) -> io::Result<Self> {
        Ok(Self { pdf: Pdf::new(out)? })
    }

    /// One page `pw` × `ph` points. `clip`: x, y, w, h in layout units.
    /// `picture(id)`: the bytes of an `Item::Image`'s picture (JPEG, or
    /// what the installed decoder reads).
    pub fn page(&mut self, items: Vec<Item>, pw: f64, ph: f64, clip: Option<[i64; 4]>, files: &dyn FontFiles, picture: &dyn Fn(u32) -> Option<Vec<u8>>) -> io::Result<()> {
        use folium_content::ops::Op;
        let mut page = Page::default();
        if let Some([x, y, w, h]) = clip {
            page.c.extend([Op::Save, Op::Rect(pt(x), ph - pt(y + h), pt(w), pt(h)), Op::Clip]);
        }
        self.pdf.items(&mut page, items, ph, files, picture)?;
        if clip.is_some() {
            page.c.push(Op::Restore);
        }
        self.pdf.end_page(page, pw, ph)
    }

    /// The faces, the page tree and the title; `creator` is the program.
    pub fn finish(self, files: &dyn FontFiles, title: &str, creator: &str) -> io::Result<(W, Stats)> {
        self.pdf.finish(files, title, creator)
    }
}

/// One block of a [`plain`] document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plain<'a> {
    /// A heading (the Heading 2 style).
    Heading(&'a str),
    /// Text, a paragraph for each line.
    Text(&'a str),
}

/// The most characters of text [`plain`] lays out; the rest is cut.
pub const PLAIN_MAX: usize = 4 << 20;

/// Text that has no page layout of its own (a message, a reader page, a
/// terminal) as a PDF on paper `w_pt` × `h_pt` points with 2 cm margins:
/// what an app hands the print sheet (printing.md §5.1, `print_text`).
pub fn plain(title: &str, blocks: &[Plain<'_>], w_pt: u32, h_pt: u32) -> io::Result<Vec<u8>> {
    let mut d = TextDoc::new();
    let heading = d.styles.by_name("Heading 2").unwrap_or(0);
    let mut left = PLAIN_MAX;
    for b in blocks {
        let (text, style) = match *b {
            Plain::Heading(t) => (t, heading),
            Plain::Text(t) => (t, 0),
        };
        for line in text.split('\n') {
            if left == 0 {
                break;
            }
            let line: String = line.trim_end_matches('\r').chars().filter(|c| !c.is_control() || *c == '\t').take(left).collect();
            left = left.saturating_sub(line.chars().count() + 1);
            d.push_para(&line, style, Vec::new());
        }
    }
    if d.blocks.len() > 1 {
        d.blocks.remove(0);
    }
    // Points to twips, kept to a sane sheet.
    let tw = |pt: u32| (pt.clamp(144, 14400) * 20) as i32;
    let margin = 1134;
    d.page = officina_text::model::PageSetup { width: tw(w_pt), height: tw(h_pt), margin_top: margin, margin_bottom: margin, margin_start: margin, margin_end: margin };
    let fonts = PinnedFonts::new().map_err(io::Error::other)?;
    export(&d, &fonts, &fonts, &Info { title: title.into() }, Vec::new(), &mut |_, _| {}).map(|(b, _)| b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_allowed() {
        assert!(uri_ok("https://example.org/a?b=c"));
        assert!(!uri_ok("javascript:alert(1)"));
        assert!(!uri_ok("file:///etc/passwd"));
    }

    /// Library faces (a stand-in and a script's Noto face) embed like the
    /// pinned ones.
    #[test]
    fn library_faces_embed() {
        use officina_text::model::CharAttrs;
        let fonts = PinnedFonts::new().unwrap();
        let mut d = TextDoc::new();
        let a = d.attrs.intern(CharAttrs { family: Some("Calibri".into()), ..Default::default() });
        d.blocks.update(0, |b| {
            let p = b.as_para_mut().unwrap();
            p.text = "Calibri text, नमस्ते, வணக்கம்".to_string();
            p.runs = vec![(0, a)];
        });
        let (pdf, stats) = export(&d, &fonts, &fonts, &Info::default(), Vec::new(), &mut |_, _| {}).unwrap();
        assert_eq!(stats.pages, 1);
        assert_eq!(stats.fonts, 3, "Carlito, Noto Sans Devanagari, Noto Sans Tamil");
        assert!(pdf.len() > 1000);
    }

    /// Emoji: the colour face's text written invisibly (still copies), each
    /// glyph once as a picture with a soft mask.
    #[test]
    fn emoji_are_pictures_over_invisible_text() {
        let fonts = PinnedFonts::new().unwrap();
        let mut d = TextDoc::new();
        d.blocks.update(0, |b| b.as_para_mut().unwrap().text = "Hi 😀🚀😀".to_string());
        let (pdf, stats) = export(&d, &fonts, &fonts, &Info::default(), Vec::new(), &mut |_, _| {}).unwrap();
        assert_eq!(stats.fonts, 2, "IBM Plex Sans, Noto Color Emoji");
        let text = String::from_utf8_lossy(&pdf);
        assert!(text.contains("/Em"), "the page names the pictures");
        assert_eq!(text.matches("/SMask").count(), 2, "two emoji pictures, one each");
    }
    #[test]
    fn plain_text_is_paged_on_the_paper_asked_for() {
        let body = "Hello,\n\nthe minutes are attached.\n".repeat(80);
        let pdf = plain("Minutes", &[Plain::Heading("Minutes"), Plain::Text("From: Ana\nTo: Ben"), Plain::Text(&body)], 612, 792).unwrap();
        let text = String::from_utf8_lossy(&pdf);
        assert!(text.starts_with("%PDF"));
        assert!(text.contains("612 792"), "US Letter pages");
        let n: usize = text.split("/Count").nth(1).and_then(|r| r.trim_start().split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()).unwrap_or(0);
        assert!(n >= 2, "240 lines take more than a page ({n})");
    }

    #[test]
    fn outline_tagged_pdfa2b_and_page_range_export() {
        use officina_text::model::{CharAttrs, ImageData, ObjectRef};
        let fonts = PinnedFonts::new().unwrap();
        let mut d = TextDoc::new();
        d.blocks.remove(0);
        d.props.title = "Round 6 Export".into();
        d.props.author = "Alice".into();

        let h1 = d.styles.by_name("Heading 1").unwrap();
        let h2 = d.styles.by_name("Heading 2").unwrap();
        d.push_para("Chapter One", h1, vec![]);
        d.push_para("Section One", h2, vec![]);
        let png = {
            let mut v = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
            v.extend_from_slice(&4u32.to_be_bytes());
            v.extend_from_slice(&4u32.to_be_bytes());
            v.extend_from_slice(&[8, 6, 0, 0, 0]);
            v
        };
        let img = d.images.add(ImageData { bytes: std::sync::Arc::from(png), width: 4, height: 4 });
        let pic = d.attrs.intern(CharAttrs {
            object: Some(ObjectRef { image: img, width: 720, height: 720, float: None, shape: false }),
            alt: Some("Badge icon".into()),
            ..Default::default()
        });
        d.push_para("\u{FFFC}", 0, vec![(0, pic)]);
        for k in 0..120 {
            d.push_para(&format!("Line {k} of long body text for multi-page export verification."), 0, vec![]);
        }

        let opts = ExportOptions {
            info: Info { title: "Round 6 Export".into() },
            author: "Alice".into(),
            subject: "Accessibility & PDF/A".into(),
            keywords: "tag,pdfa".into(),
            lang: "en-US".into(),
            bookmarks: true,
            tagged: true,
            pdfa_2b: true,
            page_range: None,
        };
        let (bytes, stats) = export_with(&d, &fonts, &fonts, &opts, Vec::new(), &mut |_, _| {}).unwrap();
        assert!(stats.pages >= 3);

        // Verify /Outlines with folium-doc!
        let fdoc = folium_doc::Doc::open(
            Box::new(folium_syntax::source::Bytes(std::sync::Arc::from(bytes.clone()))),
            b"",
        ).unwrap();
        let ol = fdoc.outline();
        assert_eq!(ol.len(), 1);
        assert_eq!(ol[0].title, "Chapter One");
        assert_eq!(ol[0].children.len(), 1);
        assert_eq!(ol[0].children[0].title, "Section One");

        // Verify Tagged PDF & PDF/A-2b structures in output PDF.
        let txt = String::from_utf8_lossy(&bytes);
        assert!(txt.contains("/StructTreeRoot"));
        assert!(txt.contains("/MarkInfo"));
        assert!(txt.contains("/ParentTree"));
        assert!(txt.contains("Badge icon"));
        assert!(txt.contains("<pdfaid:part>2</pdfaid:part>"));
        assert!(txt.contains("<pdfaid:conformance>B</pdfaid:conformance>"));
        assert!(txt.contains("/GTS_PDFA1"));
        assert!(txt.contains("/OutputIntents"));

        // Page range subset (pages 2-3 only)
        let range = parse_page_range("2-3", stats.pages).unwrap();
        assert_eq!(range, vec![2, 3]);
        let opts_sub = ExportOptions {
            page_range: Some(range),
            bookmarks: false,
            tagged: false,
            pdfa_2b: false,
            ..opts
        };
        let (_sub_bytes, sub_stats) = export_with(&d, &fonts, &fonts, &opts_sub, Vec::new(), &mut |_, _| {}).unwrap();
        assert_eq!(sub_stats.pages, 2);
    }
}
