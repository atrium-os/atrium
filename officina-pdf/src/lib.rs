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
            let span = checked_page_span(start, end, total_pages)?;
            let add = *span.end() - *span.start() + 1;
            if selected.len().saturating_add(add) > MAX_SELECTED_PAGES {
                return Err("page range too large");
            }
            for n in span {
                selected.insert(n);
            }
        } else {
            let n = p.parse::<usize>().map_err(|_| "invalid page number")?;
            if n == 0 || n > total_pages {
                return Err("page number out of bounds");
            }
            if !selected.contains(&n) && selected.len() >= MAX_SELECTED_PAGES {
                return Err("page range too large");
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
    checked_pt_finite(v)
}

/// Fractional layout units to points.
fn pt_f(v: f64) -> f64 {
    v / LU as f64
}

fn rgb(c: u32) -> [f64; 3] {
    [rgb_channel_unit(c, 16), rgb_channel_unit(c, 8), rgb_channel_unit(c, 0)]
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

/// Installs the process-wide in-process `.odiagram` renderer for
/// `officina-text` (`atrium-write` and Write PDF export, Officina D3 / Diagram D6).
///
/// Safe to call multiple times; only the first installation takes effect.
pub fn install_diagram_renderer() -> bool {
    officina_text::diagram::install(Box::new(WriteDiagramRenderer))
}

struct WriteDiagramRenderer;

fn blend_rgba_over_white(rgba: u32, opacity: f32) -> u32 {
    let r = ((rgba >> 24) & 0xFF) as f32;
    let g = ((rgba >> 16) & 0xFF) as f32;
    let b = ((rgba >> 8) & 0xFF) as f32;
    let a = (((rgba & 0xFF) as f32) / 255.0 * opacity.clamp(0.0, 1.0)).clamp(0.0, 1.0);
    let mix = |c: f32| (c * a + 255.0 * (1.0 - a)).round().clamp(0.0, 255.0) as u32;
    (mix(r) << 16) | (mix(g) << 8) | mix(b)
}

fn diag_dash_to_text(dash: &officina_diagram::model::DashPattern) -> officina_text::model::Dash {
    use officina_diagram::model::DashPattern;
    use officina_text::model::Dash;
    match dash {
        DashPattern::Solid => Dash::Solid,
        DashPattern::Dot => Dash::Dot,
        DashPattern::Dash => Dash::Dash,
        DashPattern::DashDot | DashPattern::DashDotDot => Dash::DashDot,
        DashPattern::LongDash => Dash::LongDash,
        DashPattern::Custom(v, _) => {
            if v.is_empty() {
                Dash::Solid
            } else {
                Dash::Dash
            }
        }
    }
}

fn diag_paint_rgb(paint: &officina_diagram::draw::DrawPaint, opacity: f32) -> Option<u32> {
    use officina_diagram::draw::DrawPaint;
    match paint {
        DrawPaint::Solid(c) => {
            let eff_a = ((*c & 0xFF) as f32 / 255.0) * opacity.clamp(0.0, 1.0);
            (eff_a > 1e-4).then(|| blend_rgba_over_white(*c, opacity))
        }
        DrawPaint::Linear { stops, .. } | DrawPaint::Radial { stops, .. } => {
            let mid = stops.get(stops.len() / 2).or_else(|| stops.first())?;
            let eff_a = ((mid.1 & 0xFF) as f32 / 255.0) * opacity.clamp(0.0, 1.0);
            (eff_a > 1e-4).then(|| blend_rgba_over_white(mid.1, opacity))
        }
    }
}

impl officina_text::diagram::DiagramRenderer for WriteDiagramRenderer {
    fn validate(&self, bytes: &[u8], page_index: u32) -> Result<(), String> {
        let mut lazy = officina_diagram::native::LazyDiagram::open(bytes.to_vec())
            .map_err(|e| e.to_string())?;
        let idx = page_index as usize;
        if idx >= lazy.page_count() {
            return Err(format!("diagram page index {page_index} out of bounds"));
        }
        let _ = lazy.load_page(idx).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn paint(
        &self,
        bytes: &[u8],
        page_index: u32,
        x: i64,
        y: i64,
        w: i64,
        h: i64,
        fonts: &dyn Fonts,
        out: &mut Vec<Item>,
    ) {
        if w <= 0 || h <= 0 {
            return;
        }
        let Ok(doc) = officina_diagram::native::read_diagram(bytes) else {
            return;
        };
        let idx = page_index as usize;
        let Some(page) = doc.pages.get(idx) else {
            return;
        };
        let pg_w_pt = (page.width_in * officina_diagram::units::PT_PER_IN).max(1.0);
        let pg_h_pt = (page.height_in * officina_diagram::units::PT_PER_IN).max(1.0);
        let scale = (w as f64 / pg_w_pt).min(h as f64 / pg_h_pt);
        if !scale.is_finite() || scale <= 0.0 {
            return;
        }
        let ox = x as f64 + (w as f64 - pg_w_pt * scale) / 2.0;
        let oy = y as f64 + (h as f64 - pg_h_pt * scale) / 2.0;
        let to_lu = |px: f64, py: f64| -> (i64, i64) {
            ((ox + px * scale).round() as i64, (oy + py * scale).round() as i64)
        };

        let opts = officina_diagram::draw::DrawOptions {
            for_print: true,
            include_background: true,
            page_fill: None,
        };
        let items = officina_diagram::draw::draw_page(&doc, idx, fonts, &opts);
        let mut opacity_stack: Vec<f32> = Vec::with_capacity(8);
        let mut media_cache: std::collections::HashMap<officina_diagram::model::MediaId, std::sync::Arc<officina_text::model::ImageData>> =
            std::collections::HashMap::new();
        let eff_opacity = |stack: &[f32]| -> f32 {
            stack.iter().copied().fold(1.0f32, |acc, v| acc * v.clamp(0.0, 1.0))
        };

        for item in items {
            match item {
                officina_diagram::draw::DrawItem::PushGroup { opacity, .. } => {
                    let op = if opacity.is_finite() { opacity.clamp(0.0, 1.0) } else { 1.0 };
                    if opacity_stack.len() < 64 {
                        opacity_stack.push(op);
                    }
                }
                officina_diagram::draw::DrawItem::PopGroup => {
                    let _ = opacity_stack.pop();
                }
                officina_diagram::draw::DrawItem::Path { steps, fill, stroke, .. } => {
                    use officina_diagram::geom::PathStep;
                    use officina_text::model::PathCmd;
                    let op = eff_opacity(&opacity_stack);
                    let cmds: Vec<PathCmd> = steps
                        .iter()
                        .map(|s| match *s {
                            PathStep::MoveTo(px, py) => {
                                let (lx, ly) = to_lu(px, py);
                                PathCmd::Move(lx, ly)
                            }
                            PathStep::LineTo(px, py) => {
                                let (lx, ly) = to_lu(px, py);
                                PathCmd::Line(lx, ly)
                            }
                            PathStep::CubicTo(x1, y1, x2, y2, x3, y3) => {
                                let (a, b) = to_lu(x1, y1);
                                let (c, d) = to_lu(x2, y2);
                                let (e, f) = to_lu(x3, y3);
                                PathCmd::Cubic(a, b, c, d, e, f)
                            }
                            PathStep::Close => PathCmd::Close,
                        })
                        .collect();
                    if cmds.is_empty() {
                        continue;
                    }
                    let fill_rgb = fill.as_ref().and_then(|p| diag_paint_rgb(p, op));
                    let line_spec = stroke.as_ref().and_then(|st| {
                        let eff_a = ((st.color & 0xFF) as f32 / 255.0) * op;
                        if eff_a <= 1e-4 || st.width_pt <= 0.0 {
                            return None;
                        }
                        let lw = (st.width_pt * scale).round().max((LU / 2) as f64) as i64;
                        Some((blend_rgba_over_white(st.color, op), lw, diag_dash_to_text(&st.dash)))
                    });
                    if fill_rgb.is_some() || line_spec.is_some() {
                        out.push(Item::Path { cmds, fill: fill_rgb, line: line_spec });
                    }
                }
                officina_diagram::draw::DrawItem::Text { xf, items: text_items, .. } => {
                    // `xf` maps diagram `officina_text` layout units into diagram page points.
                    let m = [
                        xf[0] * scale,
                        xf[1] * scale,
                        xf[2] * scale,
                        xf[3] * scale,
                        ox + xf[4] * scale,
                        oy + xf[5] * scale,
                    ];
                    let s = (m[0] * m[0] + m[1] * m[1]).sqrt();
                    if !s.is_finite() || s <= 1e-6 {
                        continue;
                    }
                    let det = m[0] * m[3] - m[1] * m[2];
                    let turned = det > 0.0 && (m[1].abs() > 1e-6 || m[0] < 0.0);
                    let turn = turned.then_some([m[0] / s, m[1] / s, m[2] / s, m[3] / s]);
                    let map_pt = |lx: i64, ly: i64| -> (i64, i64) {
                        let (fx, fy) = (lx as f64, ly as f64);
                        (
                            (m[0] * fx + m[2] * fy + m[4]).round() as i64,
                            (m[1] * fx + m[3] * fy + m[5]).round() as i64,
                        )
                    };
                    for ti in text_items {
                        match ti {
                            Item::Glyphs(mut run) => {
                                let (nx, ny) = map_pt(run.x, run.y);
                                run.x = nx;
                                run.y = ny;
                                run.size = ((run.size as f64) * s).round().max(1.0) as i64;
                                for g in &mut run.glyphs {
                                    g.x = ((g.x as f64) * s).round() as i64;
                                    g.dy = ((g.dy as f64) * s).round() as i64;
                                }
                                run.turn = turn;
                                out.push(Item::Glyphs(run));
                            }
                            Item::Rect { x: rx, y: ry, w: rw, h: rh, color } => {
                                use officina_text::model::PathCmd;
                                let c0 = map_pt(rx, ry);
                                let c1 = map_pt(rx + rw, ry);
                                let c2 = map_pt(rx + rw, ry + rh);
                                let c3 = map_pt(rx, ry + rh);
                                out.push(Item::Path {
                                    cmds: vec![
                                        PathCmd::Move(c0.0, c0.1),
                                        PathCmd::Line(c1.0, c1.1),
                                        PathCmd::Line(c2.0, c2.1),
                                        PathCmd::Line(c3.0, c3.1),
                                        PathCmd::Close,
                                    ],
                                    fill: Some(color),
                                    line: None,
                                });
                            }
                            _ => {}
                        }
                    }
                }
                officina_diagram::draw::DrawItem::Image { media, xf, w_pt, h_pt, crop, .. } => {
                    let op = eff_opacity(&opacity_stack);
                    if !op.is_finite()
                        || op <= 0.0
                        || !w_pt.is_finite()
                        || !h_pt.is_finite()
                        || w_pt <= 0.0
                        || h_pt <= 0.0
                        || !xf.iter().all(|v| v.is_finite())
                    {
                        continue;
                    }
                    let m = [
                        xf[0] * scale,
                        xf[1] * scale,
                        xf[2] * scale,
                        xf[3] * scale,
                        ox + xf[4] * scale,
                        oy + xf[5] * scale,
                    ];
                    if !m.iter().all(|v| v.is_finite()) {
                        continue;
                    }
                    let sx = m[0].hypot(m[1]);
                    let sy = m[2].hypot(m[3]);
                    if !sx.is_finite() || !sy.is_finite() || sx <= 1e-9 || sy <= 1e-9 {
                        continue;
                    }
                    let unit_det = (m[0] * m[3] - m[1] * m[2]) / (sx * sy);
                    if !unit_det.is_finite() || unit_det.abs() < (1.0 / 4096.0) {
                        continue;
                    }
                    let cl = if crop[0].is_finite() { crop[0].clamp(0.0, 0.99) } else { 0.0 };
                    let ct = if crop[1].is_finite() { crop[1].clamp(0.0, 0.99) } else { 0.0 };
                    let cr = if crop[2].is_finite() { crop[2].clamp(0.0, 0.99) } else { 0.0 };
                    let cb = if crop[3].is_finite() { crop[3].clamp(0.0, 0.99) } else { 0.0 };
                    let u1 = (1.0 - cr).max(cl + 1e-4).min(1.0);
                    let u0 = cl.min(u1);
                    let v1 = (1.0 - cb).max(ct + 1e-4).min(1.0);
                    let v0 = ct.min(v1);
                    let uv_rect = [u0 as f32, v0 as f32, u1 as f32, v1 as f32];
                    if let Some(item) = doc.media(media).filter(|mi| !mi.bytes.is_empty()) {
                        let data = media_cache
                            .entry(media)
                            .or_insert_with(|| {
                                std::sync::Arc::new(officina_text::model::ImageData {
                                    bytes: std::sync::Arc::from(item.bytes.as_slice()),
                                    width: item.natural_w,
                                    height: item.natural_h,
                                })
                            })
                            .clone();
                        out.push(Item::ImageXf {
                            source: officina_text::paint::ImageSource::Inline(data),
                            transform: m,
                            w: w_pt,
                            h: h_pt,
                            uv_rect,
                            opacity: op,
                        });
                    } else {
                        use officina_text::model::{Dash, PathCmd};
                        let corner = |ux: f64, uy: f64| {
                            let px = xf[0] * ux + xf[2] * uy + xf[4];
                            let py = xf[1] * ux + xf[3] * uy + xf[5];
                            to_lu(px, py)
                        };
                        let c0 = corner(0.0, 0.0);
                        let c1 = corner(w_pt, 0.0);
                        let c2 = corner(w_pt, h_pt);
                        let c3 = corner(0.0, h_pt);
                        out.push(Item::Path {
                            cmds: vec![
                                PathCmd::Move(c0.0, c0.1),
                                PathCmd::Line(c1.0, c1.1),
                                PathCmd::Line(c2.0, c2.1),
                                PathCmd::Line(c3.0, c3.1),
                                PathCmd::Close,
                            ],
                            fill: Some(0xE8ECF0),
                            line: Some((0x9AA5B1, (LU / 2).max(1), Dash::Solid)),
                        });
                    }
                }
            }
        }
    }
}

/// Writes `doc` as PDF with full [`ExportOptions`] (bookmarks, Tagged PDF, PDF/A-2b, page range).
pub fn export_with<W: Write>(doc: &TextDoc, fonts: &dyn Fonts, files: &dyn FontFiles, opts: &ExportOptions, out: W, progress: &mut dyn FnMut(usize, usize)) -> io::Result<(W, Stats)> {
    if !doc.diagrams.is_empty() {
        let _ = install_diagram_renderer();
    }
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

    #[test]
    fn write_embedded_diagram_exports_vectors_and_text_to_pdf() {
        use officina_diagram::model::{
            rgb as drgb, Color as DColor, Connect, Diagram, Fill as DFill, Shape as DShape,
            ShapeText, Stroke as DStroke, FROM_PART_BEGIN, FROM_PART_END, TO_PART_WHOLE_SHAPE,
        };
        use officina_diagram::native::write_diagram;
        use officina_diagram::routing::reroute_connected;
        use officina_text::model::{CharAttrs, Float, Wrap, OBJECT_CHAR};

        let mut diag = Diagram::new();
        let a_id = diag.alloc_id();
        let b_id = diag.alloc_id();
        let c_id = diag.alloc_id();
        let mut a = DShape::new_rect(a_id, 1.5, 4.0, 2.0, 1.0);
        a.style.fill = Some(DFill::Solid(DColor::Rgba(drgb(0x2B, 0x57, 0x9A))));
        a.text = ShapeText::plain("NodeA");
        let mut b = DShape::new_rect(b_id, 5.5, 4.0, 2.0, 1.0);
        b.style.fill = Some(DFill::Solid(DColor::Rgba(drgb(0xD8, 0x3B, 0x01))));
        b.text = ShapeText::plain("NodeB");
        let mut conn = DShape::new_connector(c_id, 2.5, 4.0, 4.5, 4.0);
        let mut cst = conn.style.stroke.unwrap_or_else(DStroke::default);
        cst.end_arrow = 4;
        cst.width_pt = 1.5;
        conn.style.stroke = Some(cst);
        let pg = &mut diag.pages[0];
        pg.add_shape(a);
        pg.add_shape(b);
        pg.add_shape(conn);
        pg.connects.push(Connect {
            from_sheet: c_id,
            from_cell: "BeginX".into(),
            from_part: FROM_PART_BEGIN,
            to_sheet: a_id,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
        pg.connects.push(Connect {
            from_sheet: c_id,
            from_cell: "EndX".into(),
            from_part: FROM_PART_END,
            to_sheet: b_id,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
        let _ = reroute_connected(pg, &[a_id, b_id]);
        let odiagram = write_diagram(&diag, None).unwrap();

        let mut d = TextDoc::new();
        let inline_ref = d.embed_diagram(odiagram.clone(), 0, 5760, 2880, None).unwrap();
        let float_ref = d
            .embed_diagram(
                odiagram,
                0,
                2880,
                1440,
                Some(Float { wrap: Wrap::Square, ..Float::default() }),
            )
            .unwrap();
        let a1 = d.attrs.intern(CharAttrs { diagram: Some(inline_ref), ..Default::default() });
        let a2 = d.attrs.intern(CharAttrs { diagram: Some(float_ref), ..Default::default() });
        d.push_para(&format!("Diagram: {OBJECT_CHAR}"), 0, vec![(0, 0), (9, a1)]);
        d.push_para(&format!("{OBJECT_CHAR} Floating diagram paragraph."), 0, vec![(0, a2), (3, 0)]);

        let fonts = PinnedFonts::new().unwrap();
        let (pdf_bytes, stats) = export(&d, &fonts, &fonts, &Info { title: "Diagram PDF".into() }, Vec::new(), &mut |_, _| {}).unwrap();
        assert!(pdf_bytes.starts_with(b"%PDF"));
        assert_eq!(stats.pages, 1);
        assert!(stats.fonts >= 1);
        let fdoc = folium_doc::Doc::open(
            Box::new(folium_syntax::source::Bytes(std::sync::Arc::from(pdf_bytes))),
            b"",
        )
        .unwrap();
        assert_eq!(fdoc.page_count(), 1);
    }
}

/// Maximum number of distinct 1-based pages `parse_page_range` will materialize.
pub const MAX_SELECTED_PAGES: usize = 100_000;

/// Validates an inclusive 1-based page span within `1..=total_pages` and [`MAX_SELECTED_PAGES`].
#[inline]
pub(crate) fn checked_page_span(
    start: usize,
    end: usize,
    total_pages: usize,
) -> Result<std::ops::RangeInclusive<usize>, &'static str> {
    if start == 0 || end == 0 || start > end || end > total_pages {
        return Err("page range out of bounds");
    }
    let count = (end - start).saturating_add(1);
    if count > MAX_SELECTED_PAGES {
        return Err("page range too large");
    }
    Ok(start..=end)
}

/// Extracts an 8-bit RGB channel at bit offset `shift` in `[0.0, 1.0]`.
#[inline]
pub(crate) fn rgb_channel_unit(c: u32, shift: u32) -> f64 {
    if shift >= 32 {
        return 0.0;
    }
    ((c >> shift) & 0xff) as f64 / 255.0
}

/// Converts layout units to finite PDF points.
#[inline]
pub(crate) fn checked_pt_finite(v: i64) -> f64 {
    let out = v as f64 / LU as f64;
    if out.is_finite() { out } else { 0.0 }
}

#[cfg(test)]
mod w21_tests {
    use super::*;

    #[test]
    fn page_range_span_rgb_and_pt_guards() {
        assert!(parse_page_range("1-200000", usize::MAX).is_err());
        assert_eq!(checked_page_span(2, 5, 10).unwrap(), 2..=5);
        assert!(checked_page_span(0, 5, 10).is_err());
        assert_eq!(rgb_channel_unit(0x00ff8000, 16), 1.0);
        assert_eq!(rgb_channel_unit(0x00ff8000, 32), 0.0);
        assert!(checked_pt_finite(i64::MAX).is_finite());
        assert!(checked_pt_finite(i64::MIN).is_finite());
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_checked_page_span() {
        let start: usize = kani::any();
        let end: usize = kani::any();
        let total_pages: usize = kani::any();
        if let Ok(span) = checked_page_span(start, end, total_pages) {
            assert!(*span.start() >= 1);
            assert!(*span.start() <= *span.end());
            assert!(*span.end() <= total_pages);
            assert!(*span.end() - *span.start() + 1 <= MAX_SELECTED_PAGES);
        }
    }

    #[kani::proof]
    fn verify_rgb_channel_unit() {
        let c: u32 = kani::any();
        let shift: u32 = kani::any();
        let u = rgb_channel_unit(c, shift);
        assert!(u.is_finite());
        assert!(u >= 0.0 && u <= 1.0);
    }

    #[kani::proof]
    fn verify_checked_pt_finite() {
        let v: i64 = kani::any();
        assert!(checked_pt_finite(v).is_finite());
    }
}
