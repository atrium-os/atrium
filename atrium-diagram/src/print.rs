//! Prelum printing & PDF export for `atrium-diagram`
//! (`docs/spec/officina-diagram.md` §7.2).
//!
//! Delegates to `officina_pdf::diagram::export` (streaming PDF 1.7 with
//! `J`/`j`/`M` stroke ops, TrueType font subsetting, Prelum-safe banded
//! gradients, `for_print: true` layer/guide omission, background compositing,
//! actual 100% scale, fit-to-page, and multi-page poster tiling) on a background
//! thread for `pergola::print::Printing` with live `Step::Relayout`.

use std::collections::HashMap;
use std::sync::mpsc;

use officina_diagram::model::{Diagram, MediaId};
use officina_pdf::diagram::{DiagramPdfOptions, DiagramPrinted, MediaPayload, ScaleMode};
use officina_pdf::FontFiles;
use officina_text::layout::{FixedFonts, Fonts, PinnedFonts};
use pergola::print::{Orientation, Paper};

/// Scaling/tiling mode for diagram printing and PDF export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrintScaleMode {
    /// Fit each foreground page onto one sheet preserving aspect ratio.
    #[default]
    FitToPage,
    /// 100% physical scale (`PageWidth x PageHeight` inches).
    ActualSize,
    /// Multi-page poster tiling with optional overlap and cut marks.
    PosterTile { overlap_pt: u16, cut_marks: bool },
}

/// Configuration for PDF generation and Prelum print relayout.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PrintConfig {
    pub paper: Paper,
    pub orientation: Orientation,
    pub margins_pt: f64,
    pub scale_mode: PrintScaleMode,
}

impl Default for PrintConfig {
    fn default() -> Self {
        PrintConfig {
            paper: Paper::A4,
            orientation: Orientation::Landscape,
            margins_pt: 24.0,
            scale_mode: PrintScaleMode::FitToPage,
        }
    }
}

impl PrintConfig {
    pub fn sheet_size_pt(&self) -> (f64, f64) {
        let w = self.paper.w_pt as f64;
        let h = self.paper.h_pt as f64;
        match self.orientation {
            Orientation::Portrait => (w.min(h).max(72.0), w.max(h).max(72.0)),
            Orientation::Landscape => (w.max(h).max(72.0), w.min(h).max(72.0)),
        }
    }
}

struct NoFontFiles;

impl FontFiles for NoFontFiles {
    fn face(&self, _face: u16) -> Option<&[u8]> {
        None
    }
}

/// Renders all foreground pages of `diagram` to PDF 1.7 bytes via
/// `officina_pdf::diagram::export_with_media`, supplying pre-decoded RGBA8 pixels
/// for embedded media items without linking an in-process image decoder.
pub fn render_pdf(
    diagram: &Diagram,
    cfg: &PrintConfig,
    fonts: &dyn Fonts,
) -> Result<Vec<u8>, String> {
    render_pdf_with_stats(diagram, cfg, fonts).map(|(bytes, _)| bytes)
}

/// Renders `diagram` to PDF 1.7 bytes and returns the `DiagramPrinted` summary.
pub fn render_pdf_with_stats(
    diagram: &Diagram,
    cfg: &PrintConfig,
    fonts: &dyn Fonts,
) -> Result<(Vec<u8>, DiagramPrinted), String> {
    let (sheet_w, sheet_h) = cfg.sheet_size_pt();
    let margin = cfg.margins_pt.clamp(0.0, (sheet_w.min(sheet_h) * 0.25).max(0.0));
    let scale = match cfg.scale_mode {
        PrintScaleMode::FitToPage => ScaleMode::FitToPage {
            paper_w_pt: sheet_w,
            paper_h_pt: sheet_h,
            margin_pt: margin,
        },
        PrintScaleMode::ActualSize => ScaleMode::ActualSize,
        PrintScaleMode::PosterTile {
            overlap_pt,
            cut_marks,
        } => ScaleMode::PosterTile {
            paper_w_pt: sheet_w,
            paper_h_pt: sheet_h,
            margin_pt: margin,
            overlap_pt: overlap_pt as f64,
            cut_marks,
        },
    };
    let opts = DiagramPdfOptions {
        scale,
        title: diagram.title.clone(),
        include_background_pages: false,
        for_print: true,
        page_fill: Some(officina_diagram::model::rgb(255, 255, 255)),
        page_indices: None,
        include_comments: false,
    };

    // Verbatim pass-through for JPEG (`image/jpeg`) avoids unnecessary CPU decode so
    // `officina-pdf` embeds the original bytes directly with `/Filter /DCTDecode`.
    let mut jpeg_raw: HashMap<MediaId, &[u8]> = HashMap::new();
    let mut decoded: HashMap<MediaId, crate::decode::Pixels> = HashMap::new();
    for item in &diagram.media {
        if item.mime.eq_ignore_ascii_case("image/jpeg")
            || item.mime.eq_ignore_ascii_case("image/jpg")
        {
            jpeg_raw.insert(item.id, item.bytes.as_slice());
            continue;
        }
        let tw = if item.natural_w > 0 { item.natural_w } else { 1024 };
        let th = if item.natural_h > 0 { item.natural_h } else { 1024 };
        if let Some(px) = crate::decode::decode_picture(&item.bytes, tw, th) {
            decoded.insert(item.id, px);
        }
    }
    let media_lookup = |mid: MediaId| {
        if let Some(&bytes) = jpeg_raw.get(&mid) {
            return Some(MediaPayload::Encoded(bytes));
        }
        decoded.get(&mid).map(|p| MediaPayload::Rgba {
            width: p.width,
            height: p.height,
            pixels: p.rgba.as_slice(),
        })
    };

    let mut progress = |_, _| {};
    let res = match PinnedFonts::new() {
        Ok(pinned) => officina_pdf::diagram::export_with_media(
            diagram,
            &opts,
            &pinned,
            &pinned,
            media_lookup,
            Vec::new(),
            &mut progress,
        ),
        Err(_) => officina_pdf::diagram::export_with_media(
            diagram,
            &opts,
            fonts,
            &NoFontFiles,
            media_lookup,
            Vec::new(),
            &mut progress,
        ),
    };
    res.map_err(|e| e.to_string())
}

/// Spawns a background thread to generate PDF bytes for `pergola::print::Printing`.
pub fn diagram_pdf(
    diagram: Diagram,
    cfg: PrintConfig,
) -> mpsc::Receiver<Result<Vec<u8>, String>> {
    let (tx, rx) = mpsc::channel();
    let tx_err = tx.clone();
    let spawned = std::thread::Builder::new()
        .name("diagram-pdf-print".into())
        .spawn(move || {
            let res = render_pdf(&diagram, &cfg, &FixedFonts);
            let _ = tx.send(res);
        });
    if let Err(e) = spawned {
        let _ = tx_err.send(Err(e.to_string()));
    }
    rx
}
