//! Diagram as PDF 1.7 (docs/spec/officina-diagram.md §2, §6.1, §7.2, §9 D4).
//!
//! Streams each diagram page through `officina_diagram::draw::draw_page` (the
//! same backend-independent display list used by the interactive canvas, SVG
//! export, and PNG rasterizer) into `folium-content` / `folium-syntax` PDF
//! streams:
//!
//! - **Physical scaling:** [`ScaleMode::ActualSize`] writes each page's
//!   MediaBox at `width_in × 72` by `height_in × 72` points (100% physical
//!   scale, independent of logical `drawing_scale`).
//! - **Fit to page:** [`ScaleMode::FitToPage`] uniformly scales and centers
//!   each page inside the requested paper dimensions and margins.
//! - **Poster tiling:** [`ScaleMode::PosterTile`] splits oversized diagrams
//!   at 100% physical scale across multiple paper sheets with clip bounds,
//!   overlap margins, optional corner cut marks, and a hard cap of
//!   [`MAX_POSTER_TILES`] tiles per diagram page.
//! - **Vector fidelity:** emits `Op::LineCap` (`J`), `Op::LineJoin` (`j`),
//!   `Op::MiterLimit` (`M`), dash patterns and offsets (`d`), both `NonZero`
//!   (`f`) and `EvenOdd` (`f*`) fill rules, [`GRADIENT_BANDS`] banded linear
//!   and radial gradients (Prelum rasterizer compatible), opacity via
//!   `ExtGState`, TrueType-subsetted regular & rotated text, and deduplicated
//!   Image XObjects supporting caller-supplied RGBA8 buffers without linking
//!   any image decoder when `default-features = false`.

use std::collections::{BTreeSet, HashMap};
use std::io::{self, Write};

use folium_content::ops::Op;
use folium_content::{Cap, Join};
use folium_syntax::write::{array, dict, int, name, nums, reference, text_string};
use folium_syntax::{Object, Ref};
use officina_diagram::comments::{comment_anchor_in, find_author, page_comments};
use officina_diagram::draw::{dash_lengths_pt, draw_page, DrawItem, DrawOptions, DrawPaint, DrawStroke};
use officina_diagram::geom::{apply, mul, Affine2D, FillRule, PathStep};
use officina_diagram::hyperlinks::{resolve_hyperlink, HyperlinkTarget};
use officina_diagram::model::{
    Diagram, LineCap, LineJoin, MediaId, Page as DiagramPage, Rgba, ShapeId, ShapeKind,
    MAX_COMMENTS_PER_PAGE, MAX_COMMENT_BYTES, MAX_GROUP_DEPTH, MAX_NAME_BYTES, MAX_SHAPES_PER_PAGE,
};
use officina_diagram::routing::shape_page_aabb;
use officina_diagram::units::PT_PER_IN;
use officina_text::layout::{Fonts, PinnedFonts};
use officina_text::LU;

use crate::out::{FinishMeta, OutlineEntry, Page, Pdf};
use crate::{FontFiles, Stats};

/// Maximum number of poster tiles emitted for a single diagram page.
pub const MAX_POSTER_TILES: usize = 400;

/// Number of solid colour bands used to paint linear and radial gradients
/// (matches `slides::GRADIENT_BANDS` so Prelum's rasterizer draws every band).
pub const GRADIENT_BANDS: usize = crate::slides::GRADIENT_BANDS;

/// Picture cache key prefix for diagram media (disjoint from Write `0..2^32`
/// and Slides `1 << 32`).
const DIAGRAM_MEDIA_KEY: u64 = 1 << 33;

/// PDF 1.7 maximum standard MediaBox dimension (200 in = 14,400 pt).
const MAX_MEDIA_PT: f64 = 14_400.0;

/// Hard upper bound on a single diagram axis before tiling (avoids float/int overflow).
const MAX_DIAGRAM_PT: f64 = 1_000_000.0;

/// Maximum nested `PushGroup` stack depth tracked during PDF emission.
const MAX_GROUP_STACK: usize = 64;

/// Hard ceiling on link annotations emitted per PDF page.
const MAX_LINK_ANNOTS_PER_PAGE: usize = 4_096;

/// Maximum hyperlinks emitted for a single shape.
const MAX_HYPERLINKS_PER_SHAPE: usize = 16;

/// Sticky note icon width/height in PDF points for `/Annot /Subtype /Text`.
const COMMENT_NOTE_SIZE_PT: f64 = 18.0;

/// Scaling and sheet-layout mode for diagram PDF export.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum ScaleMode {
    /// 100% physical scale: each PDF page MediaBox equals the diagram page's
    /// physical `width_in × 72` by `height_in × 72` points, independent of
    /// logical `Page::drawing_scale`.
    #[default]
    ActualSize,
    /// Uniformly scale and center each diagram page to fit inside
    /// `paper_w_pt × paper_h_pt` with `margin_pt` on all four sides.
    FitToPage {
        paper_w_pt: f64,
        paper_h_pt: f64,
        margin_pt: f64,
    },
    /// Tile a diagram page at 100% physical scale across multiple paper sheets
    /// (`paper_w_pt × paper_h_pt`) with `margin_pt`, tile `overlap_pt`, and
    /// optional corner `cut_marks`. Capped at [`MAX_POSTER_TILES`] tiles per
    /// diagram page.
    PosterTile {
        paper_w_pt: f64,
        paper_h_pt: f64,
        margin_pt: f64,
        overlap_pt: f64,
        cut_marks: bool,
    },
}

/// Options controlling diagram PDF export (`docs/spec/officina-diagram.md` §7.2).
#[derive(Debug, Clone, PartialEq)]
pub struct DiagramPdfOptions {
    pub scale: ScaleMode,
    /// Document title written to PDF `/Info` (falls back to `doc.title` when empty).
    pub title: String,
    /// Emit standalone background pages (`Page::is_background == true`) as their
    /// own PDF pages. Defaults to `false`; referenced background pages are still
    /// composited behind foreground pages at bottom-left `(0, 0)`.
    pub include_background_pages: bool,
    /// Omit `Print = 0` layers and `InfiniteLine` / `Guide` shapes. Defaults to `true`.
    pub for_print: bool,
    /// Optional page background fill (defaults to opaque white).
    pub page_fill: Option<Rgba>,
    /// Optional 0-based page indices into `doc.pages` to export (`None` = all eligible).
    pub page_indices: Option<Vec<usize>>,
    /// Emit review comments as PDF `/Annot /Subtype /Text` sticky notes. Defaults
    /// to `false` so standard print/PDF exports remain comment-free.
    pub include_comments: bool,
}

impl Default for DiagramPdfOptions {
    fn default() -> Self {
        DiagramPdfOptions {
            scale: ScaleMode::ActualSize,
            title: String::new(),
            include_background_pages: false,
            for_print: true,
            page_fill: Some(officina_diagram::model::rgb(255, 255, 255)),
            page_indices: None,
            include_comments: false,
        }
    }
}

impl DiagramPdfOptions {
    /// Builder helper toggling PDF `/Annot /Subtype /Text` review comment sticky notes.
    pub fn with_comments(mut self, include_comments: bool) -> Self {
        self.include_comments = include_comments;
        self
    }
}

/// Export statistics beyond [`Stats`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiagramPrinted {
    pub stats: Stats,
    /// Standalone background pages skipped because `include_background_pages == false`.
    pub skipped_backgrounds: usize,
    /// Number of diagram pages whose poster tile grid exceeded [`MAX_POSTER_TILES`]
    /// and was capped.
    pub poster_tiles_capped: usize,
}

/// Image payload for an embedded diagram [`MediaId`].
#[derive(Debug, Clone, Copy)]
pub enum MediaPayload<'a> {
    /// Pre-decoded straight RGBA8 pixels (`pixels.len() >= width * height * 4`).
    /// Embedded directly as a deflated RGB XObject (+ Gray SMask when translucent)
    /// without invoking any image decoder.
    Rgba { width: u32, height: u32, pixels: &'a [u8] },
    /// Encoded image bytes (JPEG embedded verbatim via `DCTDecode`; other formats
    /// decoded via the installed `officina_text::picture` decoder or `local-decode`).
    Encoded(&'a [u8]),
}

/// Computes the uncapped `(cols, rows)` poster-tile grid dimensions for a diagram
/// page of `page_w_pt × page_h_pt` tiled onto `paper_w_pt × paper_h_pt` paper.
pub fn poster_tile_grid(
    page_w_pt: f64,
    page_h_pt: f64,
    paper_w_pt: f64,
    paper_h_pt: f64,
    margin_pt: f64,
    overlap_pt: f64,
) -> (usize, usize) {
    let dw = sanitize_diagram_pt(page_w_pt, 11.0 * PT_PER_IN);
    let dh = sanitize_diagram_pt(page_h_pt, 8.5 * PT_PER_IN);
    let (_, _, _, tile_w, tile_h, step_x, step_y) =
        poster_sheet_metrics(paper_w_pt, paper_h_pt, margin_pt, overlap_pt);
    let cols = tile_axis_count(dw, tile_w, step_x);
    let rows = tile_axis_count(dh, tile_h, step_y);
    (cols, rows)
}

/// Exports `doc` as a PDF 1.7 stream to `out`, resolving embedded images from
/// `doc.media` (JPEG verbatim, or decoded through the installed picture decoder
/// / `local-decode`).
pub fn export<W: Write>(
    doc: &Diagram,
    opts: &DiagramPdfOptions,
    fonts: &dyn Fonts,
    files: &dyn FontFiles,
    out: W,
    progress: &mut dyn FnMut(usize, usize),
) -> io::Result<(W, DiagramPrinted)> {
    export_with_media(doc, opts, fonts, files, |_| None, out, progress)
}

/// Exports `doc` as a PDF 1.7 stream to `out`, consulting `media_lookup` first
/// for each [`MediaId`] (allowing callers to supply pre-decoded RGBA8 pixels
/// without linking an in-process image decoder) and falling back to `doc.media`.
pub fn export_with_media<'a, W: Write, F>(
    doc: &Diagram,
    opts: &DiagramPdfOptions,
    fonts: &dyn Fonts,
    files: &dyn FontFiles,
    media_lookup: F,
    out: W,
    progress: &mut dyn FnMut(usize, usize),
) -> io::Result<(W, DiagramPrinted)>
where
    F: Fn(MediaId) -> Option<MediaPayload<'a>>,
{
    let mut pdf = Pdf::new(out)?;
    let mut printed = DiagramPrinted::default();

    let candidate_indices: Vec<usize> = match &opts.page_indices {
        Some(list) => list.iter().copied().filter(|&i| i < doc.pages.len()).collect(),
        None => (0..doc.pages.len()).collect(),
    };

    let mut pages_to_export: Vec<usize> = Vec::with_capacity(candidate_indices.len());
    for idx in candidate_indices {
        let pg = &doc.pages[idx];
        if pg.is_background && !opts.include_background_pages {
            printed.skipped_backgrounds += 1;
        } else {
            pages_to_export.push(idx);
        }
    }

    // Pre-reserve the first PDF page object reference for each exported diagram
    // page so internal `/Dest` links work in both forward and backward directions.
    let mut page_first_ref: HashMap<usize, Ref> = HashMap::with_capacity(pages_to_export.len());
    for &page_idx in &pages_to_export {
        page_first_ref.entry(page_idx).or_insert_with(|| pdf.reserve_page());
    }

    let draw_opts = DrawOptions {
        for_print: opts.for_print,
        include_background: true,
        page_fill: opts.page_fill,
    };

    let mut outlines: Vec<OutlineEntry> = Vec::with_capacity(pages_to_export.len());
    let mut claimed_page_refs: BTreeSet<usize> = BTreeSet::new();
    let total = pages_to_export.len();
    for (done, &page_idx) in pages_to_export.iter().enumerate() {
        let dpage = &doc.pages[page_idx];
        let dw = sanitize_diagram_pt(dpage.width_in * PT_PER_IN, 11.0 * PT_PER_IN);
        let dh = sanitize_diagram_pt(dpage.height_in * PT_PER_IN, 8.5 * PT_PER_IN);
        let items = draw_page(doc, page_idx, fonts, &draw_opts);
        let first_pdf_page_idx = pdf.stats.pages;
        // Claim each pre-reserved page object Ref at most once so duplicate
        // entries in `opts.page_indices` never emit duplicate indirect object IDs.
        let first_ref = if claimed_page_refs.insert(page_idx) {
            page_first_ref.get(&page_idx).copied()
        } else {
            None
        };

        let first_page_h = match opts.scale {
            ScaleMode::ActualSize => {
                let pw = dw.clamp(1.0, MAX_MEDIA_PT);
                let ph = dh.clamp(1.0, MAX_MEDIA_PT);
                let base: Affine2D = [1.0, 0.0, 0.0, -1.0, 0.0, ph];
                let clip = [0.0, 0.0, pw, ph];
                let mut page = Page::default();
                emit_clipped_scene(
                    &mut pdf,
                    &mut page,
                    doc,
                    &items,
                    &base,
                    1.0,
                    clip,
                    None,
                    files,
                    &media_lookup,
                )?;
                emit_page_annotations(
                    &mut page,
                    doc,
                    dpage,
                    dh,
                    &base,
                    clip,
                    None,
                    pw,
                    ph,
                    opts,
                    &page_first_ref,
                );
                match first_ref {
                    Some(r) => pdf.end_page_with_ref(r, page, pw, ph)?,
                    None => pdf.end_page(page, pw, ph)?,
                }
                ph
            }
            ScaleMode::FitToPage { paper_w_pt, paper_h_pt, margin_pt } => {
                let pw = sanitize_paper_pt(paper_w_pt, 612.0);
                let ph = sanitize_paper_pt(paper_h_pt, 792.0);
                let max_margin = (pw.min(ph) * 0.5 - 0.5).max(0.0);
                let margin = if margin_pt.is_finite() {
                    margin_pt.clamp(0.0, max_margin)
                } else {
                    0.0
                };
                let avail_w = (pw - 2.0 * margin).max(1.0);
                let avail_h = (ph - 2.0 * margin).max(1.0);
                let scale = (avail_w / dw).min(avail_h / dh);
                let scaled_w = dw * scale;
                let scaled_h = dh * scale;
                let ox = margin + (avail_w - scaled_w) * 0.5;
                let oy_bottom = margin + (avail_h - scaled_h) * 0.5;
                let oy_top = oy_bottom + scaled_h;
                let base: Affine2D = [scale, 0.0, 0.0, -scale, ox, oy_top];
                let clip = [ox, oy_bottom, scaled_w, scaled_h];
                let mut page = Page::default();
                emit_clipped_scene(
                    &mut pdf,
                    &mut page,
                    doc,
                    &items,
                    &base,
                    scale,
                    clip,
                    None,
                    files,
                    &media_lookup,
                )?;
                emit_page_annotations(
                    &mut page,
                    doc,
                    dpage,
                    dh,
                    &base,
                    clip,
                    None,
                    pw,
                    ph,
                    opts,
                    &page_first_ref,
                );
                match first_ref {
                    Some(r) => pdf.end_page_with_ref(r, page, pw, ph)?,
                    None => pdf.end_page(page, pw, ph)?,
                }
                ph
            }
            ScaleMode::PosterTile {
                paper_w_pt,
                paper_h_pt,
                margin_pt,
                overlap_pt,
                cut_marks,
            } => {
                let (pw, ph, margin, tile_w, tile_h, step_x, step_y) =
                    poster_sheet_metrics(paper_w_pt, paper_h_pt, margin_pt, overlap_pt);
                let cols = tile_axis_count(dw, tile_w, step_x);
                let rows = tile_axis_count(dh, tile_h, step_y);
                if cols.saturating_mul(rows) > MAX_POSTER_TILES {
                    printed.poster_tiles_capped += 1;
                }
                let mut emitted = 0usize;
                'tiles: for row in 0..rows {
                    let src_y = row as f64 * step_y;
                    let vis_h = (dh - src_y).clamp(0.0, tile_h);
                    for col in 0..cols {
                        if emitted >= MAX_POSTER_TILES {
                            break 'tiles;
                        }
                        let src_x = col as f64 * step_x;
                        let vis_w = (dw - src_x).clamp(0.0, tile_w);
                        let dst_top = ph - margin;
                        let dst_bottom = dst_top - vis_h;
                        let base: Affine2D = [1.0, 0.0, 0.0, -1.0, margin - src_x, dst_top + src_y];
                        let cull = [src_x, src_y, src_x + vis_w, src_y + vis_h];
                        let clip = [margin, dst_bottom, vis_w, vis_h];
                        let mut page = Page::default();
                        emit_clipped_scene(
                            &mut pdf,
                            &mut page,
                            doc,
                            &items,
                            &base,
                            1.0,
                            clip,
                            Some(cull),
                            files,
                            &media_lookup,
                        )?;
                        emit_page_annotations(
                            &mut page,
                            doc,
                            dpage,
                            dh,
                            &base,
                            clip,
                            Some(cull),
                            pw,
                            ph,
                            opts,
                            &page_first_ref,
                        );
                        if cut_marks {
                            emit_cut_marks(
                                &mut page.c,
                                [margin, dst_bottom, margin + vis_w, dst_top],
                                pw,
                                ph,
                                margin,
                            );
                        }
                        if emitted == 0 {
                            match first_ref {
                                Some(r) => pdf.end_page_with_ref(r, page, pw, ph)?,
                                None => pdf.end_page(page, pw, ph)?,
                            }
                        } else {
                            pdf.end_page(page, pw, ph)?;
                        }
                        emitted += 1;
                    }
                }
                ph
            }
        };

        if !dpage.is_background {
            let clean_name = sanitize_pdf_text(&dpage.name, MAX_NAME_BYTES);
            let outline_title = if clean_name.trim().is_empty() {
                format!("Page-{}", page_idx + 1)
            } else {
                clean_name
            };
            outlines.push(OutlineEntry {
                level: 1,
                title: outline_title,
                page_idx: first_pdf_page_idx,
                y_pt: first_page_h,
            });
        }
        progress(done + 1, total);
    }

    // PDF 1.7 requires at least one page in `/Pages /Kids`.
    if pdf.stats.pages == 0 {
        let (pw, ph) = fallback_paper_size(opts.scale);
        pdf.end_page(Page::default(), pw, ph)?;
    }

    let title = if opts.title.is_empty() {
        doc.title.as_str()
    } else {
        opts.title.as_str()
    };
    let (w, stats) = pdf.finish_with(
        files,
        &FinishMeta {
            title,
            creator: "Atrium Diagram",
            outlines: &outlines,
            ..Default::default()
        },
    )?;
    printed.stats = stats;
    Ok((w, printed))
}

/// Convenience helper: exports `doc` into an in-memory PDF buffer using
/// [`PinnedFonts`].
pub fn print(doc: &Diagram, opts: &DiagramPdfOptions) -> io::Result<(Vec<u8>, DiagramPrinted)> {
    let fonts = PinnedFonts::new().map_err(io::Error::other)?;
    export(doc, opts, &fonts, &fonts, Vec::new(), &mut |_, _| {})
}

// ── Interactive PDF annotations (`/Link` & `/Text`) ──────────────────────────

#[allow(clippy::too_many_arguments)]
fn emit_page_annotations(
    page: &mut Page,
    doc: &Diagram,
    dpage: &DiagramPage,
    dh_pt: f64,
    base: &Affine2D,
    clip_pdf: [f64; 4],
    cull_diagram: Option<[f64; 4]>,
    pw: f64,
    ph: f64,
    opts: &DiagramPdfOptions,
    page_first_ref: &HashMap<usize, Ref>,
) {
    let page_to_pt: Affine2D = [PT_PER_IN, 0.0, 0.0, -PT_PER_IN, 0.0, dh_pt];
    let clip_x0 = clip_pdf[0];
    let clip_y0 = clip_pdf[1];
    let clip_x1 = clip_pdf[0] + clip_pdf[2].max(0.0);
    let clip_y1 = clip_pdf[1] + clip_pdf[3].max(0.0);

    // 1. Clickable `/Annot /Subtype /Link` annotations for shapes with valid hyperlinks.
    let mut visible_ids: Vec<ShapeId> = Vec::new();
    let mut seen: BTreeSet<ShapeId> = BTreeSet::new();
    for &sid in dpage.top_level.iter().take(MAX_SHAPES_PER_PAGE) {
        collect_annot_shapes(dpage, sid, opts.for_print, 0, &mut seen, &mut visible_ids);
    }

    let mut emitted_links = 0usize;
    for sid in visible_ids {
        if emitted_links >= MAX_LINK_ANNOTS_PER_PAGE {
            break;
        }
        let Some(shape) = dpage.shape(sid) else {
            continue;
        };
        if shape.hyperlinks.is_empty() {
            continue;
        }
        let Some(aabb_in) = shape_page_aabb(dpage, sid) else {
            continue;
        };
        if !aabb_in.iter().all(|v| v.is_finite()) {
            continue;
        }
        let (dx0, dy0) = apply(&page_to_pt, aabb_in[0], aabb_in[1]);
        let (dx1, dy1) = apply(&page_to_pt, aabb_in[2], aabb_in[3]);
        let dl_box = [dx0.min(dx1), dy0.min(dy1), dx0.max(dx1), dy0.max(dy1)];
        if !dl_box.iter().all(|v| v.is_finite()) {
            continue;
        }
        if let Some(cull) = cull_diagram {
            if dl_box[2] < cull[0]
                || dl_box[0] > cull[2]
                || dl_box[3] < cull[1]
                || dl_box[1] > cull[3]
            {
                continue;
            }
        }
        let (px0, py0) = apply(base, dl_box[0], dl_box[1]);
        let (px1, py1) = apply(base, dl_box[2], dl_box[3]);
        if !px0.is_finite() || !py0.is_finite() || !px1.is_finite() || !py1.is_finite() {
            continue;
        }
        let rx0 = px0.min(px1).clamp(clip_x0, clip_x1).clamp(0.0, pw);
        let ry0 = py0.min(py1).clamp(clip_y0, clip_y1).clamp(0.0, ph);
        let rx1 = px0.max(px1).clamp(clip_x0, clip_x1).clamp(0.0, pw);
        let ry1 = py0.max(py1).clamp(clip_y0, clip_y1).clamp(0.0, ph);
        if rx1 - rx0 <= 0.5 || ry1 - ry0 <= 0.5 {
            continue;
        }

        for link in shape.hyperlinks.iter().take(MAX_HYPERLINKS_PER_SHAPE) {
            if emitted_links >= MAX_LINK_ANNOTS_PER_PAGE {
                break;
            }
            match resolve_hyperlink(doc, link) {
                Some(HyperlinkTarget::InternalPage { page_idx: target_idx, .. }) => {
                    if let Some(&target_ref) = page_first_ref.get(&target_idx) {
                        page.push_annot(Object::Dict(dict([
                            ("Type", name("Annot")),
                            ("Subtype", name("Link")),
                            ("Rect", nums(&[rx0, ry0, rx1, ry1])),
                            ("Border", array([int(0), int(0), int(0)])),
                            ("Dest", array([reference(target_ref), name("Fit")])),
                        ])));
                        emitted_links += 1;
                    }
                }
                Some(HyperlinkTarget::ExternalUrl(url)) => {
                    // `resolve_hyperlink` enforces strict `https://`/`http://`/`mailto:`
                    // without whitespace/control chars (<= 4096 B); `folium_syntax::write`
                    // escapes all PDF literal string delimiters (`(`, `)`, `\`, CR/LF).
                    page.push_annot(Object::Dict(dict([
                        ("Type", name("Annot")),
                        ("Subtype", name("Link")),
                        ("Rect", nums(&[rx0, ry0, rx1, ry1])),
                        ("Border", array([int(0), int(0), int(0)])),
                        (
                            "A",
                            Object::Dict(dict([
                                ("S", name("URI")),
                                ("URI", Object::String(url.as_bytes().into())),
                            ])),
                        ),
                    ])));
                    emitted_links += 1;
                }
                None => {}
            }
        }
    }

    // 2. Optional review comment sticky notes (`/Annot /Subtype /Text`) when opted in.
    if opts.include_comments {
        for comment in page_comments(doc, dpage.id)
            .into_iter()
            .take(MAX_COMMENTS_PER_PAGE)
        {
            let Some((ax_in, ay_in)) = comment_anchor_in(dpage, comment) else {
                continue;
            };
            let (dx, dy) = apply(&page_to_pt, ax_in, ay_in);
            if !dx.is_finite() || !dy.is_finite() {
                continue;
            }
            if let Some(cull) = cull_diagram {
                if dx < cull[0] || dx > cull[2] || dy < cull[1] || dy > cull[3] {
                    continue;
                }
            }
            let (px, py) = apply(base, dx, dy);
            if !px.is_finite() || !py.is_finite() {
                continue;
            }
            let sz = COMMENT_NOTE_SIZE_PT;
            let x0 = px.clamp(0.0, (pw - sz).max(0.0));
            let y1 = py.clamp(sz.min(ph), ph);
            let x1 = (x0 + sz).min(pw);
            let y0 = (y1 - sz).max(0.0);
            if x1 - x0 <= 0.5 || y1 - y0 <= 0.5 {
                continue;
            }

            let body = sanitize_pdf_text(&comment.text, MAX_COMMENT_BYTES);
            let color = if comment.resolved {
                [0.09, 0.64, 0.29]
            } else {
                [0.96, 0.62, 0.04]
            };
            let mut note = dict([
                ("Type", name("Annot")),
                ("Subtype", name("Text")),
                ("Rect", nums(&[x0, y0, x1, y1])),
                ("Name", name("Comment")),
                ("Open", Object::Bool(false)),
                ("F", int(4)),
                ("C", nums(&color)),
                ("Contents", text_string(&body)),
            ]);
            if let Some(author) = find_author(doc, comment.author_id) {
                let author_name = sanitize_pdf_text(&author.name, MAX_NAME_BYTES);
                if !author_name.is_empty() {
                    note.insert("T", text_string(&author_name));
                }
            }
            page.push_annot(Object::Dict(note));
        }
    }
}

fn collect_annot_shapes(
    page: &DiagramPage,
    sid: ShapeId,
    for_print: bool,
    depth: usize,
    seen: &mut BTreeSet<ShapeId>,
    out: &mut Vec<ShapeId>,
) {
    if depth > MAX_GROUP_DEPTH || out.len() >= MAX_SHAPES_PER_PAGE || !seen.insert(sid) {
        return;
    }
    let Some(s) = page.shape(sid) else {
        return;
    };
    if s.kind == ShapeKind::Guide {
        return;
    }
    let (visible, print, ..) = page.effective_layer_state(&s.layer_members);
    if !visible || (for_print && !print) {
        return;
    }
    out.push(sid);
    if s.kind == ShapeKind::Group {
        for &cid in &s.children {
            collect_annot_shapes(page, cid, for_print, depth + 1, seen, out);
        }
    }
}

/// Strips disallowed control characters (preserving `\n` and `\t`) and clips to `max_bytes`
/// on a valid UTF-8 character boundary.
fn sanitize_pdf_text(raw: &str, max_bytes: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_bytes));
    for ch in raw.chars() {
        let mapped = match ch {
            '\r' => continue,
            '\n' | '\t' => ch,
            c if c.is_control() => continue,
            c => c,
        };
        if out.len().saturating_add(mapped.len_utf8()) > max_bytes {
            break;
        }
        out.push(mapped);
    }
    out
}

// ── Layout & geometry helpers ────────────────────────────────────────────────

fn sanitize_diagram_pt(v: f64, default_pt: f64) -> f64 {
    if v.is_finite() && v > 0.0 {
        v.clamp(1.0, MAX_DIAGRAM_PT)
    } else {
        default_pt
    }
}

fn sanitize_paper_pt(v: f64, default_pt: f64) -> f64 {
    if v.is_finite() && v > 0.0 {
        v.clamp(72.0, MAX_MEDIA_PT)
    } else {
        default_pt
    }
}

fn fallback_paper_size(scale: ScaleMode) -> (f64, f64) {
    match scale {
        ScaleMode::ActualSize => (11.0 * PT_PER_IN, 8.5 * PT_PER_IN),
        ScaleMode::FitToPage { paper_w_pt, paper_h_pt, .. }
        | ScaleMode::PosterTile { paper_w_pt, paper_h_pt, .. } => (
            sanitize_paper_pt(paper_w_pt, 612.0),
            sanitize_paper_pt(paper_h_pt, 792.0),
        ),
    }
}

fn poster_sheet_metrics(
    paper_w_pt: f64,
    paper_h_pt: f64,
    margin_pt: f64,
    overlap_pt: f64,
) -> (f64, f64, f64, f64, f64, f64, f64) {
    let pw = sanitize_paper_pt(paper_w_pt, 612.0);
    let ph = sanitize_paper_pt(paper_h_pt, 792.0);
    let max_margin = (pw.min(ph) * 0.5 - 1.0).max(0.0);
    let margin = if margin_pt.is_finite() {
        margin_pt.clamp(0.0, max_margin)
    } else {
        36.0_f64.min(max_margin)
    };
    let tile_w = (pw - 2.0 * margin).max(1.0);
    let tile_h = (ph - 2.0 * margin).max(1.0);
    let max_overlap = (tile_w.min(tile_h) * 0.5).max(0.0);
    let overlap = if overlap_pt.is_finite() {
        overlap_pt.clamp(0.0, max_overlap)
    } else {
        0.0
    };
    let step_x = (tile_w - overlap).max(1.0);
    let step_y = (tile_h - overlap).max(1.0);
    (pw, ph, margin, tile_w, tile_h, step_x, step_y)
}

fn tile_axis_count(diagram_len: f64, tile_len: f64, step: f64) -> usize {
    if diagram_len <= tile_len + 1e-6 {
        return 1;
    }
    let extra = (((diagram_len - tile_len) / step) - 1e-9).ceil();
    if !extra.is_finite() || extra <= 0.0 {
        1
    } else if extra >= (MAX_POSTER_TILES as f64) * 4.0 {
        // Bound conversion cleanly well above MAX_POSTER_TILES so capping detects overflow.
        (MAX_POSTER_TILES * 4) + 1
    } else {
        1usize.saturating_add(extra as usize)
    }
}

/// Emits corner registration/cut marks around `tile_box = [x0, y0, x1, y1]`
/// (PDF coordinates, bottom-left Y-up) on a `pw × ph` sheet.
fn emit_cut_marks(out: &mut Vec<Op>, tile_box: [f64; 4], pw: f64, ph: f64, margin: f64) {
    let [x0, y0, x1, y1] = tile_box;
    let mut segs: Vec<((f64, f64), (f64, f64))> = Vec::with_capacity(8);

    if margin >= 4.0 {
        let gap = (margin * 0.2).clamp(2.0, 6.0);
        let len = (margin - gap - 1.0).clamp(3.0, 14.0);
        let cx = |x: f64| x.clamp(0.5, (pw - 0.5).max(0.5));
        let cy = |y: f64| y.clamp(0.5, (ph - 0.5).max(0.5));
        // Bottom-left
        segs.push(((cx(x0 - gap - len), cy(y0)), (cx(x0 - gap), cy(y0))));
        segs.push(((cx(x0), cy(y0 - gap - len)), (cx(x0), cy(y0 - gap))));
        // Bottom-right
        segs.push(((cx(x1 + gap), cy(y0)), (cx(x1 + gap + len), cy(y0))));
        segs.push(((cx(x1), cy(y0 - gap - len)), (cx(x1), cy(y0 - gap))));
        // Top-left
        segs.push(((cx(x0 - gap - len), cy(y1)), (cx(x0 - gap), cy(y1))));
        segs.push(((cx(x0), cy(y1 + gap)), (cx(x0), cy(y1 + gap + len))));
        // Top-right
        segs.push(((cx(x1 + gap), cy(y1)), (cx(x1 + gap + len), cy(y1))));
        segs.push(((cx(x1), cy(y1 + gap)), (cx(x1), cy(y1 + gap + len))));
    } else {
        // Zero/tiny margins: emit compact inward corner ticks inside the sheet.
        let tick = 6.0_f64.min((x1 - x0) * 0.25).min((y1 - y0) * 0.25).max(1.0);
        // Bottom-left
        segs.push(((x0, y0), (x0 + tick, y0)));
        segs.push(((x0, y0), (x0, y0 + tick)));
        // Bottom-right
        segs.push(((x1 - tick, y0), (x1, y0)));
        segs.push(((x1, y0), (x1, y0 + tick)));
        // Top-left
        segs.push(((x0, y1), (x0 + tick, y1)));
        segs.push(((x0, y1 - tick), (x0, y1)));
        // Top-right
        segs.push(((x1 - tick, y1), (x1, y1)));
        segs.push(((x1, y1 - tick), (x1, y1)));
    }

    out.extend([
        Op::Save,
        Op::StrokeRgb([0.2, 0.2, 0.2]),
        Op::LineWidth(0.5),
        Op::LineCap(Cap::Butt),
        Op::LineJoin(Join::Miter),
        Op::MiterLimit(4.0),
        Op::Dash(Vec::new(), 0.0),
    ]);
    for ((ax, ay), (bx, by)) in segs {
        if (bx - ax).hypot(by - ay) > 1e-3 {
            out.push(Op::MoveTo(ax, ay));
            out.push(Op::LineTo(bx, by));
        }
    }
    out.extend([Op::Stroke, Op::Restore]);
}

// ── Display-list emission ────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
fn emit_clipped_scene<'a, W: Write, F>(
    pdf: &mut Pdf<W>,
    page: &mut Page,
    doc: &Diagram,
    items: &[DrawItem],
    base: &Affine2D,
    scale: f64,
    clip_pdf: [f64; 4],
    cull_diagram: Option<[f64; 4]>,
    files: &dyn FontFiles,
    media_lookup: &F,
) -> io::Result<()>
where
    F: Fn(MediaId) -> Option<MediaPayload<'a>>,
{
    let [cx, cy, cw, ch] = clip_pdf;
    page.c.extend([
        Op::Save,
        Op::Rect(cx, cy, cw.max(0.0), ch.max(0.0)),
        Op::Clip,
        Op::Transform(*base),
    ]);

    let mut opacity_stack: Vec<f64> = Vec::with_capacity(8);
    opacity_stack.push(1.0);
    let no_doc_img = |_: u32| None;

    for it in items {
        let cur_opacity = *opacity_stack.last().unwrap_or(&1.0);
        match it {
            DrawItem::PushGroup { opacity, .. } => {
                let op = if opacity.is_finite() {
                    f64::from(*opacity).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                if opacity_stack.len() < MAX_GROUP_STACK {
                    opacity_stack.push((cur_opacity * op).clamp(0.0, 1.0));
                }
            }
            DrawItem::PopGroup => {
                if opacity_stack.len() > 1 {
                    opacity_stack.pop();
                }
            }
            DrawItem::Path { steps, fill_rule, fill, stroke, .. } => {
                if cur_opacity <= 0.0 || steps.is_empty() {
                    continue;
                }
                let Some(aabb) = steps_aabb(steps) else {
                    continue;
                };
                if let Some(cull) = cull_diagram {
                    let pad = stroke
                        .as_ref()
                        .map_or(0.0, |s| s.width_pt.max(0.0) * s.miter_limit.clamp(1.0, 20.0))
                        + 1.0;
                    if aabb[2] + pad < cull[0]
                        || aabb[0] - pad > cull[2]
                        || aabb[3] + pad < cull[1]
                        || aabb[1] - pad > cull[3]
                    {
                        continue;
                    }
                }
                let mut geo = Vec::with_capacity(steps.len());
                steps_to_ops(steps, &mut geo);
                if geo.is_empty() {
                    continue;
                }
                if let Some(paint) = fill {
                    emit_path_fill(page, &geo, *fill_rule, paint, aabb, cur_opacity);
                }
                if let Some(st) = stroke {
                    emit_path_stroke(page, &geo, st, scale, cur_opacity);
                }
            }
            DrawItem::Image { media, xf, w_pt, h_pt, crop, .. } => {
                if cur_opacity <= 0.0 || !affine_finite(xf) || !w_pt.is_finite() || !h_pt.is_finite() || *w_pt <= 0.0 || *h_pt <= 0.0 {
                    continue;
                }
                if let Some(cull) = cull_diagram {
                    if let Some(img_bb) = image_aabb(xf, *w_pt, *h_pt) {
                        if img_bb[2] < cull[0]
                            || img_bb[0] > cull[2]
                            || img_bb[3] < cull[1]
                            || img_bb[1] > cull[3]
                        {
                            continue;
                        }
                    }
                }
                emit_image(pdf, page, doc, *media, xf, *w_pt, *h_pt, *crop, cur_opacity, media_lookup)?;
            }
            DrawItem::Text { xf, items: text_items, .. } => {
                if cur_opacity <= 0.0 || text_items.is_empty() || !affine_finite(xf) {
                    continue;
                }
                let eff_alpha = scale_alpha(255, cur_opacity);
                if eff_alpha == 0 {
                    continue;
                }
                // `pdf.items(..., ph = 0.0)` emits layout units at `(x / LU, -y / LU)`.
                // Post-multiplying `xf` by `[LU, 0, 0, -LU, 0, 0]` converts that into
                // `(x, y)` layout units and maps them via `xf` into page-space points.
                let lu = LU as f64;
                let m = mul(xf, &[lu, 0.0, 0.0, -lu, 0.0, 0.0]);
                if !affine_finite(&m) {
                    continue;
                }
                page.c.push(Op::Save);
                push_alpha(page, eff_alpha, eff_alpha);
                page.c.push(Op::Transform(m));
                pdf.items(page, text_items.iter().cloned(), 0.0, files, &no_doc_img)?;
                page.c.push(Op::Restore);
            }
        }
    }

    page.c.push(Op::Restore);
    Ok(())
}

fn emit_path_fill(
    page: &mut Page,
    geo: &[Op],
    fill_rule: FillRule,
    paint: &DrawPaint,
    aabb: [f64; 4],
    group_opacity: f64,
) {
    match paint {
        DrawPaint::Solid(c) => {
            let eff_a = scale_alpha(rgba_alpha(*c), group_opacity);
            if eff_a == 0 {
                return;
            }
            page.c.push(Op::Save);
            page.c.push(Op::FillRgb(rgba_rgb(*c)));
            push_alpha(page, eff_a, 255);
            page.c.extend(geo.iter().cloned());
            page.c.push(match fill_rule {
                FillRule::NonZero => Op::Fill,
                FillRule::EvenOdd => Op::FillEvenOdd,
            });
            page.c.push(Op::Restore);
        }
        DrawPaint::Linear { stops, from, to } => {
            if stops.is_empty()
                || !from.0.is_finite()
                || !from.1.is_finite()
                || !to.0.is_finite()
                || !to.1.is_finite()
            {
                return;
            }
            page.c.push(Op::Save);
            page.c.extend(geo.iter().cloned());
            page.c.push(match fill_rule {
                FillRule::NonZero => Op::Clip,
                FillRule::EvenOdd => Op::ClipEvenOdd,
            });
            emit_linear_gradient(page, stops, *from, *to, aabb, group_opacity);
            page.c.push(Op::Restore);
        }
        DrawPaint::Radial { stops, center, radius } => {
            if stops.is_empty()
                || !center.0.is_finite()
                || !center.1.is_finite()
                || !radius.is_finite()
            {
                return;
            }
            page.c.push(Op::Save);
            page.c.extend(geo.iter().cloned());
            page.c.push(match fill_rule {
                FillRule::NonZero => Op::Clip,
                FillRule::EvenOdd => Op::ClipEvenOdd,
            });
            emit_radial_gradient(page, stops, *center, *radius, aabb, group_opacity);
            page.c.push(Op::Restore);
        }
    }
}

fn emit_path_stroke(page: &mut Page, geo: &[Op], st: &DrawStroke, scale: f64, group_opacity: f64) {
    if !st.width_pt.is_finite() || st.width_pt <= 0.0 {
        return;
    }
    let eff_a = scale_alpha(rgba_alpha(st.color), group_opacity);
    if eff_a == 0 {
        return;
    }
    let w = st.width_pt.max(0.25 / scale.max(1e-6));
    let (pattern, phase) = match dash_lengths_pt(&st.dash, w) {
        Some((lens, ph)) => {
            let clean: Vec<f64> = lens.into_iter().filter(|v| v.is_finite() && *v > 0.0).collect();
            let clean_ph = if ph.is_finite() { ph } else { 0.0 };
            if clean.is_empty() {
                (Vec::new(), 0.0)
            } else {
                (clean, clean_ph)
            }
        }
        None => (Vec::new(), 0.0),
    };
    let miter = if st.miter_limit.is_finite() {
        st.miter_limit.max(1.0)
    } else {
        4.0
    };

    page.c.extend([
        Op::Save,
        Op::StrokeRgb(rgba_rgb(st.color)),
        Op::LineWidth(w),
        Op::LineCap(to_pdf_cap(st.cap)),
        Op::LineJoin(to_pdf_join(st.join)),
        Op::MiterLimit(miter),
        Op::Dash(pattern, phase),
    ]);
    push_alpha(page, 255, eff_a);
    page.c.extend(geo.iter().cloned());
    page.c.extend([Op::Stroke, Op::Restore]);
}

#[allow(clippy::too_many_arguments)]
fn emit_image<'a, W: Write, F>(
    pdf: &mut Pdf<W>,
    page: &mut Page,
    doc: &Diagram,
    media: MediaId,
    xf: &Affine2D,
    w_pt: f64,
    h_pt: f64,
    crop: [f64; 4],
    group_opacity: f64,
    media_lookup: &F,
) -> io::Result<()>
where
    F: Fn(MediaId) -> Option<MediaPayload<'a>>,
{
    let eff_a = scale_alpha(255, group_opacity);
    if eff_a == 0 {
        return Ok(());
    }
    let key = DIAGRAM_MEDIA_KEY | u64::from(media);
    let name = match media_lookup(media) {
        Some(MediaPayload::Rgba { width, height, pixels }) => {
            pdf.rgba_picture(page, key, || Some((width, height, pixels)))?
        }
        Some(MediaPayload::Encoded(bytes)) => {
            pdf.picture(page, key, || Some(bytes.to_vec()))?
        }
        None => {
            pdf.picture(page, key, || doc.media(media).map(|m| m.bytes.clone()))?
        }
    };

    page.c.extend([Op::Save, Op::Transform(*xf)]);
    push_alpha(page, eff_a, 255);
    let Some(xobj_name) = name else {
        // Fallback placeholder when image bytes are absent or no decoder is linked.
        page.c.extend([
            Op::FillRgb([0.85, 0.86, 0.88]),
            Op::Rect(0.0, 0.0, w_pt, h_pt),
            Op::Fill,
            Op::Restore,
        ]);
        return Ok(());
    };

    let clamp_crop = |v: f64| if v.is_finite() { v.clamp(-10.0, 0.99) } else { 0.0 };
    let (l, t, r, b) = (
        clamp_crop(crop[0]),
        clamp_crop(crop[1]),
        clamp_crop(crop[2]),
        clamp_crop(crop[3]),
    );
    let fw = w_pt / (1.0 - l - r).max(0.01);
    let fh = h_pt / (1.0 - t - b).max(0.01);
    let (x0, y0) = (-l * fw, -t * fh);

    page.c.extend([
        Op::Rect(0.0, 0.0, w_pt, h_pt),
        Op::Clip,
        Op::Transform([fw, 0.0, 0.0, -fh, x0, y0 + fh]),
        Op::XObject(xobj_name),
        Op::Restore,
    ]);
    Ok(())
}

// ── Banded gradients (Prelum rasterizer compatible) ──────────────────────────

fn sort_stops(stops: &[(f32, Rgba)]) -> Vec<(f64, [f64; 3], u8)> {
    let mut s: Vec<(f64, [f64; 3], u8)> = stops
        .iter()
        .filter(|(pos, _)| pos.is_finite())
        .map(|&(pos, col)| (f64::from(pos).clamp(0.0, 1.0), rgba_rgb(col), rgba_alpha(col)))
        .collect();
    s.sort_by(|a, b| a.0.total_cmp(&b.0));
    s
}

fn sample_stops(sorted: &[(f64, [f64; 3], u8)], t: f64) -> ([f64; 3], u8) {
    match sorted.iter().position(|x| x.0 >= t) {
        None => sorted.last().map_or(([0.0; 3], 255), |x| (x.1, x.2)),
        Some(0) => (sorted[0].1, sorted[0].2),
        Some(i) => {
            let a = sorted[i - 1];
            let b = sorted[i];
            let k = if b.0 > a.0 { (t - a.0) / (b.0 - a.0) } else { 1.0 };
            let rgb = [0, 1, 2].map(|j| a.1[j] + (b.1[j] - a.1[j]) * k);
            let alpha = (f64::from(a.2) + (f64::from(b.2) - f64::from(a.2)) * k)
                .round()
                .clamp(0.0, 255.0) as u8;
            (rgb, alpha)
        }
    }
}

fn uniform_stop_alpha(sorted: &[(f64, [f64; 3], u8)]) -> Option<u8> {
    let first = sorted.first()?.2;
    sorted.iter().all(|x| x.2 == first).then_some(first)
}

fn emit_linear_gradient(
    page: &mut Page,
    stops: &[(f32, Rgba)],
    from: (f64, f64),
    to: (f64, f64),
    aabb: [f64; 4],
    group_opacity: f64,
) {
    let sorted = sort_stops(stops);
    if sorted.is_empty() {
        return;
    }
    let pad_x = (aabb[0] - 16.0, aabb[2] + 16.0);
    let pad_y = (aabb[1] - 16.0, aabb[3] + 16.0);
    let dx = to.0 - from.0;
    let dy = to.1 - from.1;
    let len = dx.hypot(dy);
    if len < 1e-9 {
        let (rgb, a) = sample_stops(&sorted, 1.0);
        let eff_a = scale_alpha(a, group_opacity);
        if eff_a > 0 {
            push_alpha(page, eff_a, 255);
            page.c.extend([
                Op::FillRgb(rgb),
                Op::Rect(pad_x.0, pad_y.0, pad_x.1 - pad_x.0, pad_y.1 - pad_y.0),
                Op::Fill,
            ]);
        }
        return;
    }

    let max_dx = (from.0 - pad_x.0).abs().max((from.0 - pad_x.1).abs());
    let max_dy = (from.1 - pad_y.0).abs().max((from.1 - pad_y.1).abs());
    let reach = (max_dx + max_dy + len).max(32.0) * 1.5;
    let (ux, uy, vx, vy) = (dx / len, dy / len, -dy / len, dx / len);
    let pt = |t: f64, side: f64| (from.0 + ux * t + vx * side, from.1 + uy * t + vy * side);
    let n = GRADIENT_BANDS;

    if let Some(a0) = uniform_stop_alpha(&sorted) {
        let eff_a = scale_alpha(a0, group_opacity);
        if eff_a == 0 {
            return;
        }
        let seam = if eff_a == 255 { len * 0.002 } else { 0.0 };
        push_alpha(page, eff_a, 255);
        for i in 0..n {
            let t0 = if i == 0 { -reach } else { len * i as f64 / n as f64 };
            let t1 = if i + 1 == n {
                len + reach
            } else {
                len * (i + 1) as f64 / n as f64 + seam
            };
            let (rgb, _) = sample_stops(&sorted, (i as f64 + 0.5) / n as f64);
            let q = [pt(t0, -reach), pt(t1, -reach), pt(t1, reach), pt(t0, reach)];
            page.c.extend([
                Op::FillRgb(rgb),
                Op::MoveTo(q[0].0, q[0].1),
                Op::LineTo(q[1].0, q[1].1),
                Op::LineTo(q[2].0, q[2].1),
                Op::LineTo(q[3].0, q[3].1),
                Op::ClosePath,
                Op::Fill,
            ]);
        }
    } else {
        for i in 0..n {
            let (rgb, a) = sample_stops(&sorted, (i as f64 + 0.5) / n as f64);
            let eff_a = scale_alpha(a, group_opacity);
            if eff_a == 0 {
                continue;
            }
            let t0 = if i == 0 { -reach } else { len * i as f64 / n as f64 };
            let t1 = if i + 1 == n {
                len + reach
            } else {
                len * (i + 1) as f64 / n as f64
            };
            let q = [pt(t0, -reach), pt(t1, -reach), pt(t1, reach), pt(t0, reach)];
            page.c.push(Op::Save);
            push_alpha(page, eff_a, 255);
            page.c.extend([
                Op::FillRgb(rgb),
                Op::MoveTo(q[0].0, q[0].1),
                Op::LineTo(q[1].0, q[1].1),
                Op::LineTo(q[2].0, q[2].1),
                Op::LineTo(q[3].0, q[3].1),
                Op::ClosePath,
                Op::Fill,
                Op::Restore,
            ]);
        }
    }
}

fn emit_radial_gradient(
    page: &mut Page,
    stops: &[(f32, Rgba)],
    center: (f64, f64),
    radius: f64,
    aabb: [f64; 4],
    group_opacity: f64,
) {
    let sorted = sort_stops(stops);
    if sorted.is_empty() {
        return;
    }
    let r = radius.max(0.01);
    let rx0 = aabb[0].min(center.0 - r) - 16.0;
    let ry0 = aabb[1].min(center.1 - r) - 16.0;
    let rx1 = aabb[2].max(center.0 + r) + 16.0;
    let ry1 = aabb[3].max(center.1 + r) + 16.0;
    let n = GRADIENT_BANDS;

    let all_opaque = uniform_stop_alpha(&sorted)
        .is_some_and(|a| scale_alpha(a, group_opacity) == 255);

    if all_opaque {
        let (outer_rgb, _) = sample_stops(&sorted, 1.0);
        page.c.extend([
            Op::FillRgb(outer_rgb),
            Op::Rect(rx0, ry0, rx1 - rx0, ry1 - ry0),
            Op::Fill,
        ]);
        for i in (1..=n).rev() {
            let ri = r * i as f64 / n as f64;
            let (rgb, _) = sample_stops(&sorted, (i as f64 - 0.5) / n as f64);
            page.c.push(Op::FillRgb(rgb));
            emit_circle(center.0, center.1, ri, &mut page.c);
            page.c.push(Op::Fill);
        }
    } else {
        // Non-overlapping EvenOdd annuli prevent alpha compounding across bands.
        let (outer_rgb, outer_a) = sample_stops(&sorted, 1.0);
        let eff_outer = scale_alpha(outer_a, group_opacity);
        if eff_outer > 0 {
            page.c.push(Op::Save);
            push_alpha(page, eff_outer, 255);
            page.c.push(Op::FillRgb(outer_rgb));
            page.c.push(Op::Rect(rx0, ry0, rx1 - rx0, ry1 - ry0));
            emit_circle(center.0, center.1, r, &mut page.c);
            page.c.extend([Op::FillEvenOdd, Op::Restore]);
        }
        for i in (1..=n).rev() {
            let (rgb, a) = sample_stops(&sorted, (i as f64 - 0.5) / n as f64);
            let eff_a = scale_alpha(a, group_opacity);
            if eff_a == 0 {
                continue;
            }
            let r_out = r * i as f64 / n as f64;
            let r_in = r * (i - 1) as f64 / n as f64;
            page.c.push(Op::Save);
            push_alpha(page, eff_a, 255);
            page.c.push(Op::FillRgb(rgb));
            emit_circle(center.0, center.1, r_out, &mut page.c);
            if i > 1 {
                emit_circle(center.0, center.1, r_in, &mut page.c);
                page.c.push(Op::FillEvenOdd);
            } else {
                page.c.push(Op::Fill);
            }
            page.c.push(Op::Restore);
        }
    }
}

fn emit_circle(cx: f64, cy: f64, r: f64, out: &mut Vec<Op>) {
    let k = 0.552_284_75 * r;
    out.extend([
        Op::MoveTo(cx + r, cy),
        Op::CurveTo([cx + r, cy + k, cx + k, cy + r, cx, cy + r]),
        Op::CurveTo([cx - k, cy + r, cx - r, cy + k, cx - r, cy]),
        Op::CurveTo([cx - r, cy - k, cx - k, cy - r, cx, cy - r]),
        Op::CurveTo([cx + k, cy - r, cx + r, cy - k, cx + r, cy]),
        Op::ClosePath,
    ]);
}

// ── Primitive conversion helpers ─────────────────────────────────────────────

fn steps_to_ops(steps: &[PathStep], out: &mut Vec<Op>) {
    let mut has_point = false;
    for &st in steps {
        match st {
            PathStep::MoveTo(x, y) if x.is_finite() && y.is_finite() => {
                out.push(Op::MoveTo(x, y));
                has_point = true;
            }
            PathStep::LineTo(x, y) if x.is_finite() && y.is_finite() => {
                out.push(Op::LineTo(x, y));
                has_point = true;
            }
            PathStep::CubicTo(x1, y1, x2, y2, x3, y3)
                if x1.is_finite()
                    && y1.is_finite()
                    && x2.is_finite()
                    && y2.is_finite()
                    && x3.is_finite()
                    && y3.is_finite() =>
            {
                out.push(Op::CurveTo([x1, y1, x2, y2, x3, y3]));
                has_point = true;
            }
            PathStep::Close if has_point => {
                out.push(Op::ClosePath);
            }
            _ => {}
        }
    }
    if !has_point {
        out.clear();
    }
}

fn steps_aabb(steps: &[PathStep]) -> Option<[f64; 4]> {
    let mut x0 = f64::INFINITY;
    let mut y0 = f64::INFINITY;
    let mut x1 = f64::NEG_INFINITY;
    let mut y1 = f64::NEG_INFINITY;
    let mut any = false;
    let mut add = |x: f64, y: f64| {
        if x.is_finite() && y.is_finite() {
            any = true;
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
        }
    };
    for &st in steps {
        match st {
            PathStep::MoveTo(x, y) | PathStep::LineTo(x, y) => add(x, y),
            PathStep::CubicTo(a, b, c, d, e, f) => {
                add(a, b);
                add(c, d);
                add(e, f);
            }
            PathStep::Close => {}
        }
    }
    any.then_some([x0, y0, x1, y1])
}

fn image_aabb(xf: &Affine2D, w: f64, h: f64) -> Option<[f64; 4]> {
    let corners = [apply(xf, 0.0, 0.0), apply(xf, w, 0.0), apply(xf, 0.0, h), apply(xf, w, h)];
    let mut x0 = f64::INFINITY;
    let mut y0 = f64::INFINITY;
    let mut x1 = f64::NEG_INFINITY;
    let mut y1 = f64::NEG_INFINITY;
    for (x, y) in corners {
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        x0 = x0.min(x);
        y0 = y0.min(y);
        x1 = x1.max(x);
        y1 = y1.max(y);
    }
    Some([x0, y0, x1, y1])
}

fn affine_finite(m: &Affine2D) -> bool {
    m.iter().all(|v| v.is_finite())
}

fn rgba_rgb(c: Rgba) -> [f64; 3] {
    [
        f64::from((c >> 24) & 0xFF) / 255.0,
        f64::from((c >> 16) & 0xFF) / 255.0,
        f64::from((c >> 8) & 0xFF) / 255.0,
    ]
}

fn rgba_alpha(c: Rgba) -> u8 {
    (c & 0xFF) as u8
}

fn scale_alpha(alpha: u8, opacity: f64) -> u8 {
    (f64::from(alpha) * opacity.clamp(0.0, 1.0))
        .round()
        .clamp(0.0, 255.0) as u8
}

fn push_alpha(page: &mut Page, fill: u8, stroke: u8) {
    if let Some(op) = page.alpha(fill, stroke) {
        page.c.push(op);
    }
}

fn to_pdf_cap(cap: LineCap) -> Cap {
    match cap {
        LineCap::Butt => Cap::Butt,
        LineCap::Round => Cap::Round,
        LineCap::Square => Cap::Square,
    }
}

fn to_pdf_join(join: LineJoin) -> Join {
    match join {
        LineJoin::Miter => Join::Miter,
        LineJoin::Round => Join::Round,
        LineJoin::Bevel => Join::Bevel,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::FRAC_PI_4;
    use std::sync::Arc;

    use folium_content::{interpret, Shared};
    use folium_doc::Doc as PdfDoc;
    use folium_render::{Renderer, View};
    use folium_syntax::source::Bytes as SyntaxBytes;
    use folium_syntax::Document as SyntaxDoc;
    use officina_diagram::model::{
        rgba, Color, DashPattern, Fill, GeomRow, GeomSection, GradientStop, Layer, Page as DiagPage,
        Shape, ShapeKind, ShapeStyle, ShapeText, Stroke,
    };

    /// Decompresses every page content stream via `folium-doc` into UTF-8 text.
    fn page_streams(pdf: &[u8]) -> Vec<((f64, f64), String)> {
        // Also verify raw `folium-syntax` opens it cleanly.
        let _syntax = SyntaxDoc::open(Box::new(SyntaxBytes(Arc::from(pdf)))).expect("folium-syntax opens PDF");
        let doc = PdfDoc::open(Box::new(SyntaxBytes(Arc::from(pdf))), b"").expect("folium-doc opens PDF");
        (0..doc.page_count())
            .map(|i| {
                let pg = doc.page(i).expect("page");
                let streams = doc.contents(&pg).expect("contents");
                let mut raw = Vec::new();
                for st in &streams {
                    let dec = doc.syntax.decode(st).expect("decode stream");
                    raw.extend_from_slice(&dec.data);
                    raw.push(b'\n');
                }
                let w = pg.media_box.x1 - pg.media_box.x0;
                let h = pg.media_box.y1 - pg.media_box.y0;
                ((w, h), String::from_utf8_lossy(&raw).into_owned())
            })
            .collect()
    }

    /// Renders every PDF page via `folium-content` + `folium-render` at 1 px/pt
    /// and asserts zero skipped operators (Prelum rasterizer compatibility).
    fn render_pdf(pdf: &[u8]) -> Vec<((f64, f64), u32, u32, Vec<u8>)> {
        let doc = PdfDoc::open(Box::new(SyntaxBytes(Arc::from(pdf))), b"").expect("folium-doc opens PDF");
        let shared = Shared::new();
        let renderer = Renderer::new();
        (0..doc.page_count())
            .map(|i| {
                let pg = doc.page(i).expect("page");
                let contents = doc.contents(&pg).expect("contents");
                let crop = folium_content::Rect::new(pg.crop_box.x0, pg.crop_box.y0, pg.crop_box.x1, pg.crop_box.y1);
                let dl = interpret(&doc.syntax, &shared, &contents, &pg.resources, Some(crop), &|| false)
                    .expect("interpret");
                assert!(dl.skipped.is_empty(), "Folium skipped operators: {:?}", dl.skipped);
                let view = View { crop, rotate: 0, scale: 1.0 };
                let (vw, vh) = view.size();
                let (pm, _) = renderer.render(
                    &doc.syntax,
                    &dl,
                    &view,
                    (0, 0, vw.ceil() as u32, vh.ceil() as u32),
                    &|| false,
                );
                ((crop.width(), crop.height()), pm.width(), pm.height(), pm.data().to_vec())
            })
            .collect()
    }

    fn px(page: &((f64, f64), u32, u32, Vec<u8>), x: u32, y: u32) -> [u8; 3] {
        let idx = ((y * page.1 + x) * 4) as usize;
        [page.3[idx], page.3[idx + 1], page.3[idx + 2]]
    }

    #[test]
    fn actual_size_mediabox_matches_physical_inches_ignoring_drawing_scale() {
        let fonts = PinnedFonts::new().unwrap();
        let mut d = Diagram::new();
        d.pages[0].width_in = 10.0;
        d.pages[0].height_in = 6.0;
        // 1 in = 10 ft logical drawing scale must NOT change physical print size!
        d.pages[0].page_scale = 1.0;
        d.pages[0].drawing_scale = 120.0;
        let mut r = Shape::new_rect(10, 1.0, 1.0, 2.0, 2.0);
        r.style.fill = Some(Fill::Solid(Color::rgb(0xFF, 0x00, 0x00)));
        d.pages[0].add_shape(r);

        let (pdf, printed) = export(&d, &DiagramPdfOptions::default(), &fonts, &fonts, Vec::new(), &mut |_, _| {}).unwrap();
        assert_eq!(printed.stats.pages, 1);
        let streams = page_streams(&pdf);
        assert_eq!(streams.len(), 1);
        assert!((streams[0].0.0 - 720.0).abs() < 1e-3, "10 in = 720 pt, got {}", streams[0].0.0);
        assert!((streams[0].0.1 - 432.0).abs() < 1e-3, "6 in = 432 pt, got {}", streams[0].0.1);

        let rendered = render_pdf(&pdf);
        // Shape sits at Visio (1..3 in, 1..3 in) = top-down y in (3..5 in) = (216..360 pt).
        let c = px(&rendered[0], 144, 288);
        assert!(c[0] > 220 && c[1] < 40 && c[2] < 40, "red box at physical position: {c:?}");
    }

    #[test]
    fn fit_to_page_scales_and_centers_inside_margins() {
        let fonts = PinnedFonts::new().unwrap();
        let mut d = Diagram::new();
        d.pages[0].width_in = 20.0; // 1440 pt wide
        d.pages[0].height_in = 10.0; // 720 pt tall
        let mut r = Shape::new_rect(10, 0.0, 0.0, 20.0, 10.0);
        r.style.fill = Some(Fill::Solid(Color::rgb(0x00, 0x80, 0xFF)));
        r.style.stroke = Some(Stroke::none());
        d.pages[0].add_shape(r);

        let opts = DiagramPdfOptions {
            scale: ScaleMode::FitToPage {
                paper_w_pt: 612.0,
                paper_h_pt: 792.0,
                margin_pt: 36.0,
            },
            ..Default::default()
        };
        let (pdf, printed) = export(&d, &opts, &fonts, &fonts, Vec::new(), &mut |_, _| {}).unwrap();
        assert_eq!(printed.stats.pages, 1);
        let rendered = render_pdf(&pdf);
        assert_eq!(rendered[0].0, (612.0, 792.0));
        // Margin stays white; center of sheet is blue!
        assert_eq!(px(&rendered[0], 10, 10), [255, 255, 255]);
        assert_eq!(px(&rendered[0], 306, 396), [0, 128, 255]);
        // Top/bottom letterbox bands stay white (scaled height = 540 * 0.5 = 270 pt, centered on 792 -> y in 261..531).
        assert_eq!(px(&rendered[0], 306, 100), [255, 255, 255]);
    }

    #[test]
    fn poster_tiling_count_overlap_cut_marks_and_tile_cap() {
        let fonts = PinnedFonts::new().unwrap();
        let mut d = Diagram::new();
        // 15 in x 12 in = 1080 pt x 864 pt.
        // Paper 612 x 792, margin 36 -> tile 540 x 720.
        // Overlap 36 -> step_x = 504, step_y = 684.
        // cols = 1 + ceil((1080 - 540) / 504) = 1 + 2 = 3; rows = 1 + ceil((864 - 720) / 684) = 2 -> 6 tiles.
        d.pages[0].width_in = 15.0;
        d.pages[0].height_in = 12.0;
        let mut r = Shape::new_rect(10, 0.0, 0.0, 15.0, 12.0);
        r.style.fill = Some(Fill::Solid(Color::rgb(0x22, 0xAA, 0x44)));
        r.style.stroke = Some(Stroke::none());
        d.pages[0].add_shape(r);
        // Red marker straddling the tile 0 / tile 1 overlap band (x in 504..540 pt = 7.0..7.5 in,
        // top of page: Visio y in 10..11 in -> diagram y in 72..144 pt).
        let mut seam_marker = Shape::new_rect(11, 7.1, 10.0, 0.3, 1.0);
        seam_marker.style.fill = Some(Fill::Solid(Color::rgb(0xEE, 0x11, 0x11)));
        seam_marker.style.stroke = Some(Stroke::none());
        d.pages[0].add_shape(seam_marker);

        assert_eq!(poster_tile_grid(1080.0, 864.0, 612.0, 792.0, 36.0, 36.0), (3, 2));

        let opts_marks = DiagramPdfOptions {
            scale: ScaleMode::PosterTile {
                paper_w_pt: 612.0,
                paper_h_pt: 792.0,
                margin_pt: 36.0,
                overlap_pt: 36.0,
                cut_marks: true,
            },
            ..Default::default()
        };
        let (pdf_marks, printed_marks) = export(&d, &opts_marks, &fonts, &fonts, Vec::new(), &mut |_, _| {}).unwrap();
        assert_eq!(printed_marks.stats.pages, 6);
        assert_eq!(printed_marks.poster_tiles_capped, 0);
        let streams_marks = page_streams(&pdf_marks);
        assert_eq!(streams_marks.len(), 6);
        // Cut marks draw 8 short dark-gray strokes (`0.2 0.2 0.2 RG`) in the margin of each tile.
        assert!(streams_marks[0].1.contains("0.2 0.2 0.2 RG"), "cut marks emitted");
        let rendered_marks = render_pdf(&pdf_marks);
        assert_eq!(rendered_marks.len(), 6);
        // Margin stays white outside tile clip.
        assert_eq!(px(&rendered_marks[0], 10, 10), [255, 255, 255]);
        // Overlap seam marker (diagram x = 518.4 pt, y = 108 pt):
        // On tile 0 (src_x = 0): sheet x = 36 + 518.4 = 554, sheet y = 36 + 108 = 144.
        // On tile 1 (src_x = 504): sheet x = 36 + 14.4 = 50, sheet y = 36 + 108 = 144.
        let t0_seam = px(&rendered_marks[0], 554, 144);
        let t1_seam = px(&rendered_marks[1], 50, 144);
        assert!(t0_seam[0] > 200 && t0_seam[1] < 40, "overlap marker on tile 0 right edge: {t0_seam:?}");
        assert!(t1_seam[0] > 200 && t1_seam[1] < 40, "overlap marker on tile 1 left edge: {t1_seam:?}");

        let opts_no_marks = DiagramPdfOptions {
            scale: ScaleMode::PosterTile {
                paper_w_pt: 612.0,
                paper_h_pt: 792.0,
                margin_pt: 36.0,
                overlap_pt: 36.0,
                cut_marks: false,
            },
            ..Default::default()
        };
        let (pdf_no_marks, _) = export(&d, &opts_no_marks, &fonts, &fonts, Vec::new(), &mut |_, _| {}).unwrap();
        let streams_no_marks = page_streams(&pdf_no_marks);
        assert!(!streams_no_marks[0].1.contains("0.2 0.2 0.2 RG"), "no cut marks when disabled");

        // Cap test: huge 300 in x 300 in diagram -> capped at MAX_POSTER_TILES (400).
        let mut huge = Diagram::new();
        huge.pages[0].width_in = 300.0;
        huge.pages[0].height_in = 300.0;
        let opts_cap = DiagramPdfOptions {
            scale: ScaleMode::PosterTile {
                paper_w_pt: 612.0,
                paper_h_pt: 792.0,
                margin_pt: 36.0,
                overlap_pt: 0.0,
                cut_marks: false,
            },
            ..Default::default()
        };
        let (pdf_cap, printed_cap) = export(&huge, &opts_cap, &fonts, &fonts, Vec::new(), &mut |_, _| {}).unwrap();
        assert_eq!(printed_cap.stats.pages, MAX_POSTER_TILES);
        assert_eq!(printed_cap.poster_tiles_capped, 1);
        let doc_cap = PdfDoc::open(Box::new(SyntaxBytes(Arc::from(pdf_cap))), b"").unwrap();
        assert_eq!(doc_cap.page_count(), MAX_POSTER_TILES);
    }

    #[test]
    fn emits_cap_join_miter_dash_and_nonzero_evenodd_fills() {
        let fonts = PinnedFonts::new().unwrap();
        let mut d = Diagram::new();
        d.pages[0].width_in = 4.0;
        d.pages[0].height_in = 4.0;

        // Shape 1: Round cap (1 J), Bevel join (2 j), MiterLimit 6.5 (6.5 M), custom dash + phase ([5 3] 1.5 d).
        let mut s1 = Shape::new_rect(10, 0.5, 0.5, 1.0, 1.0);
        s1.style.fill = Some(Fill::Solid(Color::rgb(0x10, 0x20, 0x30)));
        s1.style.stroke = Some(Stroke {
            color: Some(Color::rgb(0xAA, 0x00, 0x00)),
            width_pt: 3.0,
            cap: LineCap::Round,
            join: LineJoin::Bevel,
            miter_limit: 6.5,
            dash: DashPattern::Custom(vec![5.0, 3.0], 1.5),
            ..Default::default()
        });
        d.pages[0].add_shape(s1);

        // Shape 2: Square cap (2 J), Round join (1 j), EvenOdd compound path (outer + inner square = hollow ring).
        let mut s2 = Shape::new_rect(11, 2.0, 0.5, 1.5, 1.5);
        s2.geoms = vec![GeomSection {
            ix: 0,
            rows: vec![
                // Outer square
                GeomRow::RelMoveTo { x: 0.0, y: 0.0 },
                GeomRow::RelLineTo { x: 1.0, y: 0.0 },
                GeomRow::RelLineTo { x: 1.0, y: 1.0 },
                GeomRow::RelLineTo { x: 0.0, y: 1.0 },
                GeomRow::RelLineTo { x: 0.0, y: 0.0 },
                // Inner cutout (same winding order: EvenOdd leaves hole!)
                GeomRow::RelMoveTo { x: 0.25, y: 0.25 },
                GeomRow::RelLineTo { x: 0.75, y: 0.25 },
                GeomRow::RelLineTo { x: 0.75, y: 0.75 },
                GeomRow::RelLineTo { x: 0.25, y: 0.75 },
                GeomRow::RelLineTo { x: 0.25, y: 0.25 },
            ],
            ..Default::default()
        }];
        s2.style.fill = Some(Fill::Solid(Color::rgb(0x00, 0xAA, 0x00)));
        s2.style.stroke = Some(Stroke {
            color: Some(Color::rgb(0x00, 0x00, 0xAA)),
            width_pt: 2.0,
            cap: LineCap::Square,
            join: LineJoin::Round,
            miter_limit: 2.0,
            dash: DashPattern::DashDot,
            ..Default::default()
        });
        d.pages[0].add_shape(s2);

        let (pdf, _) = export(&d, &DiagramPdfOptions::default(), &fonts, &fonts, Vec::new(), &mut |_, _| {}).unwrap();
        let streams = page_streams(&pdf);
        let ops = &streams[0].1;
        assert!(ops.contains("1 J\n"), "Round cap emitted:\n{ops}");
        assert!(ops.contains("2 j\n"), "Bevel join emitted:\n{ops}");
        assert!(ops.contains("6.5 M\n"), "Miter limit 6.5 emitted:\n{ops}");
        assert!(ops.contains("[5 3] 1.5 d\n"), "Custom dash + phase emitted:\n{ops}");
        assert!(ops.contains("2 J\n"), "Square cap emitted:\n{ops}");
        assert!(ops.contains("1 j\n"), "Round join emitted:\n{ops}");
        assert!(ops.contains("\nf\n"), "NonZero fill emitted:\n{ops}");
        assert!(ops.contains("\nf*\n"), "EvenOdd fill emitted:\n{ops}");

        // Render and verify the EvenOdd center is hollow (white) while the ring border is green!
        let rendered = render_pdf(&pdf);
        // Shape 2 is at x = 2.0..3.5 in (144..252 pt), Visio y = 0.5..2.0 in -> screen y = 2.0..3.5 in (144..252 pt).
        let center_px = px(&rendered[0], 198, 198);
        let ring_px = px(&rendered[0], 158, 198);
        assert_eq!(center_px, [255, 255, 255], "EvenOdd cutout stays white");
        assert!(ring_px[1] > 140 && ring_px[0] < 30, "EvenOdd ring is green: {ring_px:?}");
    }

    #[test]
    fn banded_linear_and_radial_gradients_and_group_alpha() {
        let fonts = PinnedFonts::new().unwrap();
        let mut d = Diagram::new();
        d.pages[0].width_in = 6.0;
        d.pages[0].height_in = 4.0;

        // Linear gradient from black (left) to white (right).
        let mut lin = Shape::new_rect(10, 0.0, 2.0, 6.0, 2.0);
        lin.style.fill = Some(Fill::Linear {
            stops: vec![
                GradientStop { pos: 0.0, color: Color::rgb(0x00, 0x00, 0x00) },
                GradientStop { pos: 1.0, color: Color::rgb(0xFF, 0xFF, 0xFF) },
            ],
            angle_deg: 0.0,
        });
        lin.style.stroke = Some(Stroke::none());
        d.pages[0].add_shape(lin);

        // Radial gradient from red (center) to blue (edge), with translucent group opacity.
        let mut rad = Shape::new_rect(11, 0.5, 0.25, 2.0, 1.5);
        rad.style.fill = Some(Fill::Radial {
            stops: vec![
                GradientStop { pos: 0.0, color: Color::Rgba(rgba(255, 0, 0, 255)) },
                GradientStop { pos: 1.0, color: Color::Rgba(rgba(0, 0, 255, 255)) },
            ],
            cx: 0.5,
            cy: 0.5,
            radius: 0.5,
        });
        rad.style.opacity = Some(0.5);
        rad.style.stroke = Some(Stroke::none());
        d.pages[0].add_shape(rad);

        // Varying-alpha linear gradient (opaque blue -> transparent blue).
        let mut lin_alpha = Shape::new_rect(12, 3.0, 0.25, 2.5, 1.5);
        lin_alpha.style.fill = Some(Fill::Linear {
            stops: vec![
                GradientStop { pos: 0.0, color: Color::Rgba(rgba(0, 0, 255, 255)) },
                GradientStop { pos: 1.0, color: Color::Rgba(rgba(0, 0, 255, 32)) },
            ],
            angle_deg: 0.0,
        });
        lin_alpha.style.stroke = Some(Stroke::none());
        d.pages[0].add_shape(lin_alpha);

        let (pdf, _) = export(&d, &DiagramPdfOptions::default(), &fonts, &fonts, Vec::new(), &mut |_, _| {}).unwrap();
        let raw_pdf = String::from_utf8_lossy(&pdf);
        assert!(raw_pdf.contains("/ExtGState"), "alpha ExtGState written");
        assert!(raw_pdf.contains("/ca "), "fill opacity ca written");

        let streams = page_streams(&pdf);
        let fill_count = streams[0].1.matches("\nf\n").count() + streams[0].1.matches("\nf*\n").count();
        assert!(fill_count >= 2 * GRADIENT_BANDS, "expected >= {} gradient bands, got {fill_count}", 2 * GRADIENT_BANDS);

        let rendered = render_pdf(&pdf);
        // Linear gradient sits on top half (y in 0..144 pt).
        let left = px(&rendered[0], 10, 72)[0];
        let mid = px(&rendered[0], 216, 72)[0];
        let right = px(&rendered[0], 420, 72)[0];
        assert!(left < 30 && right > 225, "linear gradient dark->light: {left}..{right}");
        assert!((96..160).contains(&mid), "linear gradient midpoint: {mid}");

        // Translucent radial gradient over white blends red at center toward pink (~255, 128, 128).
        let rad_center = px(&rendered[0], 108, 216);
        assert!(rad_center[0] > 230 && (100..165).contains(&rad_center[1]), "translucent radial center: {rad_center:?}");
    }

    #[test]
    fn rotated_and_regular_truetype_subsetted_text() {
        let fonts = PinnedFonts::new().unwrap();
        let mut d = Diagram::new();
        d.pages[0].width_in = 6.0;
        d.pages[0].height_in = 4.0;

        let mut regular = Shape::new_rect(10, 0.5, 2.2, 2.5, 1.0);
        regular.text = ShapeText::plain("Hello PDF");
        d.pages[0].add_shape(regular);

        let mut rotated = Shape::new_rect(11, 3.2, 0.8, 2.0, 1.0);
        rotated.xform.angle = FRAC_PI_4; // 45 deg CCW
        rotated.text = ShapeText::plain("Rotated 45");
        d.pages[0].add_shape(rotated);

        let (pdf, printed) = export(&d, &DiagramPdfOptions::default(), &fonts, &fonts, Vec::new(), &mut |_, _| {}).unwrap();
        assert!(printed.stats.fonts >= 1, "TrueType subset font embedded");
        let streams = page_streams(&pdf);
        assert!(streams[0].1.contains("BT\n"), "text object emitted");
        assert!(streams[0].1.contains("]TJ\n"), "subsetted glyph array emitted");
        // Verify rotated text emitted a non-axis-aligned transform matrix (`0.7071...`).
        assert!(streams[0].1.contains("0.707"), "45-deg rotated transform emitted:\n{}", streams[0].1);

        let rendered = render_pdf(&pdf);
        // Dark text ink must appear inside the regular box (x 36..216, y 57..130).
        let dark_pixels = (40..210)
            .flat_map(|x| (60..125).map(move |y| (x, y)))
            .filter(|&(x, y)| px(&rendered[0], x, y)[0] < 128)
            .count();
        assert!(dark_pixels > 40, "rendered regular text ink: {dark_pixels}");
    }

    #[test]
    fn background_page_compositing_and_print_layer_guide_omission() {
        let fonts = PinnedFonts::new().unwrap();
        let mut d = Diagram::new();
        // Foreground page: 6 x 4 in.
        d.pages[0].width_in = 6.0;
        d.pages[0].height_in = 4.0;
        d.pages[0].back_page = Some(2);
        d.pages[0].layers = vec![
            Layer { id: 0, name: "Printable".into(), visible: true, print: true, ..Default::default() },
            Layer { id: 1, name: "NoPrint".into(), visible: true, print: false, ..Default::default() },
        ];

        // Shape on Print = 0 layer (must be omitted from PDF!).
        let mut no_print = Shape::new_rect(10, 0.5, 0.5, 1.0, 1.0);
        no_print.layer_members = vec![1];
        no_print.style.fill = Some(Fill::Solid(Color::rgb(0xFF, 0x00, 0x00)));
        d.pages[0].add_shape(no_print);

        // Construction guide shape (must be omitted from PDF!).
        let mut guide = Shape::new_rect(11, 2.0, 0.5, 1.0, 1.0);
        guide.kind = ShapeKind::Guide;
        guide.style.fill = Some(Fill::Solid(Color::rgb(0xFF, 0x00, 0xFF)));
        d.pages[0].add_shape(guide);

        // Printable shape on foreground page.
        let mut fg_box = Shape::new_rect(12, 4.0, 0.5, 1.0, 1.0);
        fg_box.layer_members = vec![0];
        fg_box.style.fill = Some(Fill::Solid(Color::rgb(0x00, 0x00, 0xFF)));
        d.pages[0].add_shape(fg_box);

        // Background page with different size (4 x 2 in), bottom-left aligned at (0, 0).
        let mut bg = DiagPage::new(2, "BG-Title");
        bg.is_background = true;
        bg.width_in = 4.0;
        bg.height_in = 2.0;
        let mut bg_box = Shape::new_rect(20, 0.0, 0.0, 1.5, 1.5);
        bg_box.style.fill = Some(Fill::Solid(Color::rgb(0x00, 0xCC, 0x00)));
        bg_box.style.stroke = Some(Stroke::none());
        bg.add_shape(bg_box);
        d.pages.push(bg);

        // Default: standalone background page skipped, composited behind page 0.
        let (pdf, printed) = export(&d, &DiagramPdfOptions::default(), &fonts, &fonts, Vec::new(), &mut |_, _| {}).unwrap();
        assert_eq!(printed.stats.pages, 1);
        assert_eq!(printed.skipped_backgrounds, 1);

        let rendered = render_pdf(&pdf);
        // Background green box sits at Visio (0..1.5, 0..1.5) = screen x (0..108), y (2.5..4.0 in = 180..288 pt).
        let bg_px = px(&rendered[0], 20, 250);
        assert!(bg_px[1] > 180 && bg_px[0] < 30, "background composited at bottom-left: {bg_px:?}");
        // Print = 0 red shape at Visio (0.5..1.5, 0.5..1.5) = screen x (36..108), y (180..252) must NOT overwrite bg green!
        let noprint_px = px(&rendered[0], 72, 216);
        assert!(noprint_px[1] > 180 && noprint_px[0] < 30, "Print=0 layer omitted: {noprint_px:?}");
        // Guide shape at Visio (2..3, 0.5..1.5) = screen x (144..216), y (180..252) must stay white!
        assert_eq!(px(&rendered[0], 180, 216), [255, 255, 255], "Guide shape omitted");
        // Printable foreground blue box at Visio (4..5, 0.5..1.5) = screen x (288..360), y (180..252).
        let fg_px = px(&rendered[0], 324, 216);
        assert!(fg_px[2] > 200 && fg_px[0] < 30, "foreground printable shape rendered: {fg_px:?}");

        // Opt-in to include standalone background pages as separate PDF pages.
        let opts_with_bg = DiagramPdfOptions {
            include_background_pages: true,
            ..Default::default()
        };
        let (_, printed_bg) = export(&d, &opts_with_bg, &fonts, &fonts, Vec::new(), &mut |_, _| {}).unwrap();
        assert_eq!(printed_bg.stats.pages, 2);
        assert_eq!(printed_bg.skipped_backgrounds, 0);
    }

    #[test]
    fn deduplicated_rgba_media_xobjects_work_without_image_decoder() {
        let fonts = PinnedFonts::new().unwrap();
        let mut d = Diagram::new();
        d.pages[0].width_in = 5.0;
        d.pages[0].height_in = 3.0;
        let media_id: MediaId = 7;

        // Place the same MediaId twice (Foreign shape + Picture-filled shape).
        let mut img1 = Shape::new_rect(10, 0.5, 0.5, 1.5, 1.5);
        img1.kind = ShapeKind::Foreign { media: Some(media_id) };
        img1.geoms.clear();
        d.pages[0].add_shape(img1);

        let mut img2 = Shape::new_rect(11, 2.5, 0.5, 1.5, 1.5);
        img2.style = ShapeStyle {
            fill: Some(Fill::Picture { media: media_id, crop: [0.0; 4] }),
            stroke: Some(Stroke::none()),
            ..Default::default()
        };
        d.pages[0].add_shape(img2);

        // Caller supplies pre-decoded 4x4 translucent orange RGBA8 buffer directly.
        let rgba_buf: Vec<u8> = [255u8, 128, 0, 200].repeat(16);
        let (pdf, printed) = export_with_media(
            &d,
            &DiagramPdfOptions::default(),
            &fonts,
            &fonts,
            |id| {
                (id == media_id).then_some(MediaPayload::Rgba {
                    width: 4,
                    height: 4,
                    pixels: &rgba_buf,
                })
            },
            Vec::new(),
            &mut |_, _| {},
        )
        .unwrap();

        assert_eq!(printed.stats.pages, 1);
        assert_eq!(printed.stats.images, 1, "same MediaId deduplicated to 1 Image XObject");
        let raw = String::from_utf8_lossy(&pdf);
        assert!(raw.contains("/SMask"), "translucent RGBA emits /SMask");

        let rendered = render_pdf(&pdf);
        // Both placements render blended orange over white (~255, 155, 55).
        let p1 = px(&rendered[0], 90, 126);
        let p2 = px(&rendered[0], 234, 126);
        assert_eq!(p1, p2, "both deduplicated image placements render identically");
        assert!(p1[0] > 230 && (130..185).contains(&p1[1]) && p1[2] < 90, "blended orange: {p1:?}");
    }

    #[test]
    fn hostile_empty_and_non_finite_inputs_produce_valid_pdf_without_panicking() {
        let fonts = PinnedFonts::new().unwrap();
        let mut d = Diagram::new();
        d.pages[0].is_background = true; // 0 foreground pages
        let (pdf, printed) = export(&d, &DiagramPdfOptions::default(), &fonts, &fonts, Vec::new(), &mut |_, _| {}).unwrap();
        assert_eq!(printed.stats.pages, 1, "PDF 1.7 fallback blank page emitted");
        assert_eq!(printed.skipped_backgrounds, 1);
        let _ = page_streams(&pdf);

        // Non-finite dimensions & stroke parameters must never panic or emit NaN.
        let mut weird = Diagram::new();
        weird.pages[0].width_in = f64::NAN;
        weird.pages[0].height_in = f64::INFINITY;
        let mut s = Shape::new_rect(10, 0.5, 0.5, 1.0, 1.0);
        s.style.stroke = Some(Stroke {
            miter_limit: f64::NAN,
            dash: DashPattern::Custom(vec![f64::NAN, -2.0, 4.0], f64::INFINITY),
            ..Default::default()
        });
        weird.pages[0].add_shape(s);
        let (pdf2, _) = export(&weird, &DiagramPdfOptions::default(), &fonts, &fonts, Vec::new(), &mut |_, _| {}).unwrap();
        let streams = page_streams(&pdf2);
        assert!(!streams[0].1.contains("NaN") && !streams[0].1.contains("inf"));
    }

    #[test]
    fn multi_page_mixed_sizes_and_progress_callbacks() {
        let fonts = PinnedFonts::new().unwrap();
        let mut d = Diagram::new();
        d.pages[0].width_in = 11.0;
        d.pages[0].height_in = 8.5;
        let mut p2 = DiagPage::new(2, "Portrait");
        p2.width_in = 8.5;
        p2.height_in = 11.0;
        p2.add_shape(Shape::new_rect(20, 1.0, 1.0, 2.0, 2.0));
        d.pages.push(p2);

        let mut seen = Vec::new();
        let (pdf, printed) = export(
            &d,
            &DiagramPdfOptions::default(),
            &fonts,
            &fonts,
            Vec::new(),
            &mut |done, total| seen.push((done, total)),
        )
        .unwrap();
        assert_eq!(printed.stats.pages, 2);
        assert_eq!(seen, vec![(1, 2), (2, 2)]);
        let streams = page_streams(&pdf);
        assert_eq!(streams.len(), 2);
        assert!((streams[0].0.0 - 792.0).abs() < 1e-3 && (streams[0].0.1 - 612.0).abs() < 1e-3);
        assert!((streams[1].0.0 - 612.0).abs() < 1e-3 && (streams[1].0.1 - 792.0).abs() < 1e-3);
    }

    #[test]
    fn evenodd_gradient_clip_preserves_hollow_center() {
        let fonts = PinnedFonts::new().unwrap();
        let mut d = Diagram::new();
        d.pages[0].width_in = 6.0;
        d.pages[0].height_in = 3.0;

        let make_donut = |id: u32, x: f64, y: f64| {
            let mut s = Shape::new_rect(id, x, y, 2.0, 2.0);
            // Outer square + inner square in the SAME winding order:
            // NonZero clip would fill the hole; EvenOdd (`W* n`) preserves the hollow center!
            s.geoms = vec![GeomSection {
                ix: 0,
                rows: vec![
                    GeomRow::RelMoveTo { x: 0.0, y: 0.0 },
                    GeomRow::RelLineTo { x: 1.0, y: 0.0 },
                    GeomRow::RelLineTo { x: 1.0, y: 1.0 },
                    GeomRow::RelLineTo { x: 0.0, y: 1.0 },
                    GeomRow::RelLineTo { x: 0.0, y: 0.0 },
                    GeomRow::RelMoveTo { x: 0.25, y: 0.25 },
                    GeomRow::RelLineTo { x: 0.75, y: 0.25 },
                    GeomRow::RelLineTo { x: 0.75, y: 0.75 },
                    GeomRow::RelLineTo { x: 0.25, y: 0.75 },
                    GeomRow::RelLineTo { x: 0.25, y: 0.25 },
                ],
                ..Default::default()
            }];
            s.style.stroke = Some(Stroke::none());
            s
        };

        // Donut 1: Linear gradient (red -> blue) clipped with EvenOdd (`W* n`).
        let mut lin_donut = make_donut(10, 0.5, 0.5);
        lin_donut.style.fill = Some(Fill::Linear {
            stops: vec![
                GradientStop { pos: 0.0, color: Color::rgb(0xEE, 0x11, 0x11) },
                GradientStop { pos: 1.0, color: Color::rgb(0x11, 0x22, 0xEE) },
            ],
            angle_deg: 0.0,
        });
        d.pages[0].add_shape(lin_donut);

        // Donut 2: Radial gradient (green center -> purple edge) clipped with EvenOdd (`W* n`).
        let mut rad_donut = make_donut(11, 3.5, 0.5);
        rad_donut.style.fill = Some(Fill::Radial {
            stops: vec![
                GradientStop { pos: 0.0, color: Color::rgb(0x11, 0xDD, 0x22) },
                GradientStop { pos: 1.0, color: Color::rgb(0x88, 0x11, 0xCC) },
            ],
            cx: 0.5,
            cy: 0.5,
            radius: 0.6,
        });
        d.pages[0].add_shape(rad_donut);

        let (pdf, _) = export(&d, &DiagramPdfOptions::default(), &fonts, &fonts, Vec::new(), &mut |_, _| {}).unwrap();
        let streams = page_streams(&pdf);
        let ops = &streams[0].1;
        let eo_clips = ops.matches("W* n\n").count();
        assert!(eo_clips >= 2, "expected at least 2 EvenOdd clips (`W* n`), got {eo_clips}:\n{ops}");

        // Render via folium-content + folium-render (asserts dl.skipped.is_empty()).
        let rendered = render_pdf(&pdf);

        // Donut 1 sits at x = 0.5..2.5 in (36..180 pt), y = 0.5..2.5 in (36..180 pt).
        // Center (108, 108) must remain pure white (hollow); left/right ring bands show red & blue.
        assert_eq!(px(&rendered[0], 108, 108), [255, 255, 255], "linear gradient donut hole stays white");
        let lin_left = px(&rendered[0], 50, 108);
        let lin_right = px(&rendered[0], 166, 108);
        assert!(lin_left[0] > 180 && lin_left[2] < 80, "linear donut left ring is red: {lin_left:?}");
        assert!(lin_right[2] > 180 && lin_right[0] < 80, "linear donut right ring is blue: {lin_right:?}");

        // Donut 2 sits at x = 3.5..5.5 in (252..396 pt), y = 0.5..2.5 in (36..180 pt).
        // Center (324, 108) must remain pure white (hollow); ring pixel (270, 108) is painted.
        assert_eq!(px(&rendered[0], 324, 108), [255, 255, 255], "radial gradient donut hole stays white");
        let rad_ring = px(&rendered[0], 270, 108);
        assert!(rad_ring != [255, 255, 255], "radial donut ring is painted: {rad_ring:?}");
    }

    #[test]
    fn interactive_pdf_emits_outlines_internal_dest_and_escaped_external_links() {
        use officina_diagram::model::Hyperlink;

        let fonts = PinnedFonts::new().unwrap();
        let mut d = Diagram::new();
        d.pages[0].name = "Overview (Main)".into();
        d.pages[0].width_in = 8.0;
        d.pages[0].height_in = 6.0;

        // Background page should NOT appear in `/Outlines` when skipped.
        let mut bg = DiagPage::new(2, "Master Background");
        bg.is_background = true;
        d.pages.push(bg);

        let mut p2 = DiagPage::new(3, "Details — Architecture");
        p2.width_in = 8.0;
        p2.height_in = 6.0;

        // Page 1 shape 10: internal forward link to Page 2 (`Details — Architecture`).
        let mut s_internal = Shape::new_rect(10, 1.0, 3.0, 2.0, 1.0);
        s_internal.hyperlinks.push(Hyperlink {
            name: "Row_1".into(),
            description: "Go to details".into(),
            address: String::new(),
            sub_address: "details — architecture".into(),
            new_window: false,
        });
        d.pages[0].add_shape(s_internal);

        // Page 1 shape 11: safe external HTTPS URL with parentheses (must be PDF-escaped!).
        let mut s_ext = Shape::new_rect(11, 4.0, 3.0, 2.0, 1.0);
        s_ext.hyperlinks.push(Hyperlink {
            name: "Row_1".into(),
            description: "Wiki".into(),
            address: "https://en.wikipedia.org/wiki/Rust_(lang)".into(),
            sub_address: String::new(),
            new_window: false,
        });
        d.pages[0].add_shape(s_ext);

        // Page 1 shape 12: safe mailto link.
        let mut s_mail = Shape::new_rect(12, 1.0, 1.0, 2.0, 1.0);
        s_mail.hyperlinks.push(Hyperlink {
            name: "Row_1".into(),
            description: "Contact".into(),
            address: "mailto:team@example.org".into(),
            sub_address: String::new(),
            new_window: false,
        });
        d.pages[0].add_shape(s_mail);

        // Page 2 shape 20: backward internal link to Page 1.
        let mut s_back = Shape::new_rect(20, 1.0, 1.0, 2.0, 1.0);
        s_back.hyperlinks.push(Hyperlink {
            name: "Row_1".into(),
            description: "Back".into(),
            address: String::new(),
            sub_address: "Overview (Main)".into(),
            new_window: false,
        });
        p2.add_shape(s_back);
        d.pages.push(p2);

        let (pdf, printed) =
            export(&d, &DiagramPdfOptions::default(), &fonts, &fonts, Vec::new(), &mut |_, _| {})
                .unwrap();
        assert_eq!(printed.stats.pages, 2);
        assert_eq!(printed.stats.links, 4, "2 internal + 2 external links counted");

        let raw = String::from_utf8_lossy(&pdf);
        // Document Outline referenced from Catalog with both foreground pages and escaped parens.
        assert!(raw.contains("/Type /Outlines"), "Outlines dict present");
        assert!(raw.contains("/PageMode /UseOutlines"), "Catalog sets PageMode");
        assert!(raw.contains("Overview \\(Main\\)"), "Outline title parens PDF-escaped");
        assert!(!raw.contains("Master Background"), "Skipped background page absent from Outlines");

        // Internal page links emit `/Dest [<ref> 0 R /Fit]`.
        assert!(raw.contains("/Subtype /Link"), "Link annotations emitted");
        assert!(raw.contains("0 R /Fit]"), "Internal page /Dest [... /Fit] emitted");

        // External links emit `/A << /S /URI /URI (...) >>` with escaped parens.
        assert!(
            raw.contains("/URI (https://en.wikipedia.org/wiki/Rust_\\(lang\\))"),
            "External URI parens escaped cleanly"
        );
        assert!(raw.contains("/URI (mailto:team@example.org)"), "mailto URI emitted");

        // Verify structural validity & `/Outlines` with `folium-doc`.
        let fdoc = PdfDoc::open(Box::new(SyntaxBytes(Arc::from(pdf.as_slice()))), b"").unwrap();
        assert_eq!(fdoc.page_count(), 2);
        let ol = fdoc.outline();
        assert_eq!(ol.len(), 2, "2 foreground page outline entries");
        assert_eq!(ol[0].title, "Overview (Main)");
        assert_eq!(ol[1].title, "Details — Architecture");
        let p0 = fdoc.page(0).unwrap();
        let annots = fdoc.syntax.resolve(p0.dict.get("Annots").unwrap()).unwrap();
        let arr = annots.as_array().unwrap();
        assert_eq!(arr.len(), 3, "page 0 has 3 link annotations");
    }

    #[test]
    fn interactive_pdf_refuses_hostile_urls_and_injection_attempts() {
        use officina_diagram::model::Hyperlink;

        let fonts = PinnedFonts::new().unwrap();
        let mut d = Diagram::new();
        d.pages[0].width_in = 8.0;
        d.pages[0].height_in = 6.0;

        let hostile = [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "data:text/html,<script>alert(1)</script>",
            "https://example.com/a) >> /S /JavaScript /JS (alert(1)",
            "https://example.com/line\n/S /JavaScript",
            "https://example.com/cr\r/S /JavaScript",
        ];
        for (i, url) in hostile.iter().enumerate() {
            let mut s = Shape::new_rect(10 + i as u32, 0.5 + i as f64, 2.0, 0.8, 0.8);
            s.hyperlinks.push(Hyperlink {
                name: "Row_1".into(),
                description: "Evil".into(),
                address: (*url).into(),
                sub_address: String::new(),
                new_window: false,
            });
            d.pages[0].add_shape(s);
        }

        // Also test a valid URL containing no whitespace but hostile-looking parens/brackets:
        // must be strictly PDF-string-escaped so it cannot break out of `(...)`.
        let mut s_tricky = Shape::new_rect(99, 0.5, 0.5, 1.0, 1.0);
        s_tricky.hyperlinks.push(Hyperlink {
            name: "Row_1".into(),
            description: "Tricky".into(),
            address: "https://example.com/a)>>/S/JavaScript".into(),
            sub_address: String::new(),
            new_window: false,
        });
        d.pages[0].add_shape(s_tricky);

        let (pdf, printed) =
            export(&d, &DiagramPdfOptions::default(), &fonts, &fonts, Vec::new(), &mut |_, _| {})
                .unwrap();
        assert_eq!(printed.stats.links, 1, "only the 1 valid non-whitespace HTTPS link emitted");
        let raw = String::from_utf8_lossy(&pdf);
        assert!(!raw.contains("javascript:"), "javascript: refused");
        assert!(!raw.contains("file:///"), "file: refused");
        assert!(!raw.contains("data:text/html"), "data: refused");
        assert!(
            raw.contains("/URI (https://example.com/a\\)>>/S/JavaScript)"),
            "tricky paren is escaped inside PDF literal string"
        );
        // Confirm PDF parses cleanly with zero syntax corruption.
        let fdoc = PdfDoc::open(Box::new(SyntaxBytes(Arc::from(pdf.as_slice()))), b"").unwrap();
        assert_eq!(fdoc.page_count(), 1);
    }

    #[test]
    fn interactive_pdf_comments_opt_in_default_false_vs_true() {
        use officina_diagram::model::{CommentAuthor, CommentEntry};

        let fonts = PinnedFonts::new().unwrap();
        let mut d = Diagram::new();
        d.pages[0].width_in = 8.0;
        d.pages[0].height_in = 6.0;
        d.pages[0].add_shape(Shape::new_rect(10, 2.0, 2.0, 2.0, 1.0));
        d.comment_authors.push(CommentAuthor {
            id: 1,
            name: "Reviewer (QA)".into(),
            initials: "RQ".into(),
        });
        d.comments.push(CommentEntry {
            id: 1,
            page_id: d.pages[0].id,
            shape_id: Some(10),
            author_id: 1,
            x_in: 2.0,
            y_in: 3.0,
            date_iso: "2026-12-02T12:00:00Z".into(),
            text: "Check (alignment) & \\escape\\ cleanly".into(),
            resolved: false,
        });

        // Default (`include_comments: false`): standard print stays comment-free!
        let (pdf_default, _) =
            export(&d, &DiagramPdfOptions::default(), &fonts, &fonts, Vec::new(), &mut |_, _| {})
                .unwrap();
        let raw_default = String::from_utf8_lossy(&pdf_default);
        assert!(!raw_default.contains("/Subtype /Text"), "default print omits comment notes");
        assert!(!raw_default.contains("Check \\(alignment\\)"), "comment body omitted by default");

        // Opt-in (`with_comments(true)`): emits `/Annot /Subtype /Text` sticky notes!
        let opts_comments = DiagramPdfOptions::default().with_comments(true);
        let (pdf_notes, printed_notes) =
            export(&d, &opts_comments, &fonts, &fonts, Vec::new(), &mut |_, _| {}).unwrap();
        assert_eq!(printed_notes.stats.links, 0, "sticky notes do not inflate link count");
        let raw_notes = String::from_utf8_lossy(&pdf_notes);
        assert!(raw_notes.contains("/Subtype /Text"), "sticky note annotation emitted");
        assert!(raw_notes.contains("/Name /Comment"), "Comment icon set");
        assert!(
            raw_notes.contains("Check \\(alignment\\) & \\\\escape\\\\ cleanly"),
            "comment contents properly PDF-escaped"
        );
        assert!(
            raw_notes.contains("Reviewer \\(QA\\)"),
            "comment author properly PDF-escaped"
        );

        let parsed = PdfDoc::open(Box::new(SyntaxBytes(Arc::from(pdf_notes.as_slice()))), b"").unwrap();
        let p0 = parsed.page(0).unwrap();
        let annots = parsed.syntax.resolve(p0.dict.get("Annots").unwrap()).unwrap();
        assert_eq!(annots.as_array().unwrap().len(), 1);
    }

    #[test]
    fn duplicate_page_indices_emit_distinct_valid_page_object_refs() {
        use officina_diagram::model::Hyperlink;

        let fonts = PinnedFonts::new().unwrap();
        let mut d = Diagram::new();
        d.pages[0].name = "Page-1".into();
        d.pages[0].width_in = 6.0;
        d.pages[0].height_in = 4.0;
        let mut s = Shape::new_rect(10, 1.0, 1.0, 2.0, 1.0);
        s.hyperlinks.push(Hyperlink {
            name: "Row_1".into(),
            description: "Self".into(),
            address: String::new(),
            sub_address: "Page-1".into(),
            new_window: false,
        });
        d.pages[0].add_shape(s);

        let opts = DiagramPdfOptions {
            page_indices: Some(vec![0, 0]),
            ..Default::default()
        };
        let (pdf, printed) = export(&d, &opts, &fonts, &fonts, Vec::new(), &mut |_, _| {}).unwrap();
        assert_eq!(printed.stats.pages, 2);

        let fdoc = PdfDoc::open(Box::new(SyntaxBytes(Arc::from(pdf.as_slice()))), b"").unwrap();
        assert_eq!(fdoc.page_count(), 2);
        let p0 = fdoc.page(0).unwrap();
        let p1 = fdoc.page(1).unwrap();
        assert_ne!(p0.r, p1.r, "duplicate page_indices must not reuse PDF object Ref");
        let _ = page_streams(&pdf);
    }
}
