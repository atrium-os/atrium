//! Structural & visual diagram diff engine (`docs/spec/officina-diagram.md`).
//!
//! Compares two [`Diagram`] revisions (`base` → `target`), matching pages by
//! [`PageId`] first with a case-insensitive page-name fallback (for re-imported
//! `.vsdx`/`.drawio`/`.excalidraw` revisions), matching shapes by [`ShapeId`],
//! and reporting bounded, deterministic structural/visual diffs, Markdown
//! changelogs, and per-page overlay highlights (including removed ghost boxes).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use crate::model::{
    Color, CommentEntry, Connect, DashPattern, Diagram, Fill, Guide, Page, Rgba, Shape, ShapeId,
    Stroke, FROM_PART_BEGIN, FROM_PART_END, MAX_COMMENTS_PER_PAGE, MAX_CONNECTS,
    MAX_GUIDES_PER_PAGE, MAX_PAGES, MAX_PROPS_PER_SHAPE, MAX_SHAPES_PER_PAGE,
};
use crate::routing::shape_page_aabb;
use crate::shapesheet::{resolve_shape_fields, resolve_style, ResolvedStyle};

/// Hard ceiling on total [`ShapeDiff`] entries emitted by [`diff_diagrams`].
pub const MAX_DIFF_ENTRIES: usize = 4_096;

/// Hard byte ceiling on the Markdown summary produced by [`diff_summary_markdown`].
pub const MAX_DIFF_MD_BYTES: usize = 512 * 1024;

/// Geometric comparison tolerance in Visio inches (`1e-3 in`).
const GEOM_EPS_IN: f64 = 1e-3;
/// Style scalar comparison tolerance (points / opacity).
const STYLE_EPS: f64 = 1e-3;
/// Finite coordinate magnitude bound matching the diagram engine.
const MAX_COORD_IN: f64 = 1e9;
/// Maximum displayed characters for text snippets in Markdown and highlight labels.
const MAX_SNIPPET_CHARS: usize = 80;
/// Maximum characters for shape/page display names in diff entries.
const MAX_LABEL_CHARS: usize = 96;

/// Classification of a page-level or shape-level diff entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChangeKind {
    Added,
    Removed,
    Modified,
}

impl ChangeKind {
    const fn as_label(self) -> &'static str {
        match self {
            ChangeKind::Added => "Added",
            ChangeKind::Removed => "Removed",
            ChangeKind::Modified => "Modified",
        }
    }
}

/// Specific aspect of a [`Shape`] that changed between `base` and `target`.
#[derive(Debug, Clone, PartialEq)]
pub enum ShapeChangeDetail {
    MovedResized {
        dx_in: f64,
        dy_in: f64,
        dw_in: f64,
        dh_in: f64,
    },
    TextChanged {
        before: String,
        after: String,
    },
    StyleChanged,
    DataChanged {
        keys: Vec<String>,
    },
    ConnectorRewired,
    MasterChanged,
}

/// One shape-level difference detected between `base` and `target`.
#[derive(Debug, Clone, PartialEq)]
pub struct ShapeDiff {
    pub page_idx: usize,
    pub page_name: String,
    pub shape_id: ShapeId,
    pub shape_name: String,
    pub kind: ChangeKind,
    pub details: Vec<ShapeChangeDetail>,
    pub bbox_in: Option<[f64; 4]>,
}

/// Page-level summary of changes detected between `base` and `target`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageDiffSummary {
    pub page_idx: usize,
    pub page_name: String,
    pub status: ChangeKind,
    pub added: usize,
    pub removed: usize,
    pub modified: usize,
    pub guides_changed: usize,
    pub comments_changed: usize,
}

/// Full structural & visual diff between two [`Diagram`] revisions.
#[derive(Debug, Clone, PartialEq)]
pub struct DiagramDiff {
    pub pages: Vec<PageDiffSummary>,
    pub shape_diffs: Vec<ShapeDiff>,
    pub truncated: bool,
}

/// Visual overlay box for one changed shape on a page (in page-space inches `[x0, y0, x1, y1]`).
#[derive(Debug, Clone, PartialEq)]
pub struct DiffHighlight {
    pub shape_id: ShapeId,
    pub kind: ChangeKind,
    pub bbox_in: [f64; 4],
    pub label: String,
}

/// Computes a bounded, deterministic structural & visual diff from `base` to `target`.
///
/// Pages are matched by [`crate::model::PageId`] first, then by case-insensitive page
/// name fallback so re-imported revisions keep page identity intact. Shapes within
/// matched pages are paired by [`ShapeId`]. Total [`ShapeDiff`] entries are strictly
/// capped at [`MAX_DIFF_ENTRIES`], setting `truncated = true` when the cap is reached.
pub fn diff_diagrams(base: &Diagram, target: &Diagram) -> DiagramDiff {
    let base_pages: &[Page] = &base.pages[..base.pages.len().min(MAX_PAGES)];
    let target_pages: &[Page] = &target.pages[..target.pages.len().min(MAX_PAGES)];

    // Match pages: pass 1 by exact PageId, pass 2 by case-insensitive trimmed name.
    let mut base_used = vec![false; base_pages.len()];
    let mut target_match: Vec<Option<usize>> = vec![None; target_pages.len()];

    for (ti, tp) in target_pages.iter().enumerate() {
        if let Some(bi) = base_pages
            .iter()
            .enumerate()
            .position(|(bi, bp)| !base_used[bi] && bp.id == tp.id)
        {
            base_used[bi] = true;
            target_match[ti] = Some(bi);
        }
    }

    for (ti, tp) in target_pages.iter().enumerate() {
        if target_match[ti].is_some() {
            continue;
        }
        let t_norm = tp.name.trim().to_ascii_lowercase();
        if t_norm.is_empty() {
            continue;
        }
        if let Some(bi) = base_pages.iter().enumerate().position(|(bi, bp)| {
            !base_used[bi] && bp.name.trim().to_ascii_lowercase() == t_norm
        }) {
            base_used[bi] = true;
            target_match[ti] = Some(bi);
        }
    }

    let mut pages = Vec::new();
    let mut shape_diffs = Vec::new();
    let mut truncated = false;

    // 1. Target pages (matched or newly added).
    for (ti, tp) in target_pages.iter().enumerate() {
        match target_match[ti] {
            Some(bi) => {
                let bp = &base_pages[bi];
                diff_matched_page(
                    base,
                    bp,
                    bi,
                    target,
                    tp,
                    ti,
                    &mut pages,
                    &mut shape_diffs,
                    &mut truncated,
                );
            }
            None => {
                diff_added_page(target, tp, ti, &mut pages, &mut shape_diffs, &mut truncated);
            }
        }
    }

    // 2. Removed pages (present only in `base`).
    // Assign page_idx starting after `target_pages.len()` so removed-page highlights never
    // collide with live `target` page indices in `page_diff_highlights`.
    let mut removed_ord = 0usize;
    for (bi, bp) in base_pages.iter().enumerate() {
        if base_used[bi] {
            continue;
        }
        let synthetic_idx = target_pages.len().saturating_add(removed_ord);
        removed_ord = removed_ord.saturating_add(1);
        diff_removed_page(
            base,
            bp,
            bi,
            synthetic_idx,
            &mut pages,
            &mut shape_diffs,
            &mut truncated,
        );
    }

    DiagramDiff {
        pages,
        shape_diffs,
        truncated,
    }
}

#[allow(clippy::too_many_arguments)]
fn diff_matched_page(
    base: &Diagram,
    bp: &Page,
    base_idx: usize,
    target: &Diagram,
    tp: &Page,
    target_idx: usize,
    pages_out: &mut Vec<PageDiffSummary>,
    diffs_out: &mut Vec<ShapeDiff>,
    truncated: &mut bool,
) {
    let base_shapes = index_page_shapes(bp);
    let target_shapes = index_page_shapes(tp);
    let base_connects = index_connector_glue(bp);
    let target_connects = index_connector_glue(tp);

    let mut all_ids: BTreeSet<ShapeId> = BTreeSet::new();
    for &id in base_shapes.keys() {
        all_ids.insert(id);
    }
    for &id in target_shapes.keys() {
        all_ids.insert(id);
    }

    let mut added = 0usize;
    let mut removed = 0usize;
    let mut modified = 0usize;

    for sid in all_ids {
        match (base_shapes.get(&sid), target_shapes.get(&sid)) {
            (None, Some(&ts)) => {
                added += 1;
                push_shape_diff(
                    diffs_out,
                    truncated,
                    ShapeDiff {
                        page_idx: target_idx,
                        page_name: tp.name.clone(),
                        shape_id: sid,
                        shape_name: display_shape_name(target, target_idx, ts),
                        kind: ChangeKind::Added,
                        details: Vec::new(),
                        bbox_in: shape_bbox_in(tp, ts),
                    },
                );
            }
            (Some(&bs), None) => {
                removed += 1;
                push_shape_diff(
                    diffs_out,
                    truncated,
                    ShapeDiff {
                        page_idx: target_idx,
                        page_name: tp.name.clone(),
                        shape_id: sid,
                        shape_name: display_shape_name(base, base_idx, bs),
                        kind: ChangeKind::Removed,
                        details: Vec::new(),
                        bbox_in: shape_bbox_in(bp, bs),
                    },
                );
            }
            (Some(&bs), Some(&ts)) => {
                let details = diff_shape_pair(
                    base,
                    bp,
                    base_idx,
                    bs,
                    base_connects.get(&sid).map(Vec::as_slice).unwrap_or(&[]),
                    target,
                    tp,
                    target_idx,
                    ts,
                    target_connects.get(&sid).map(Vec::as_slice).unwrap_or(&[]),
                );
                if !details.is_empty() {
                    modified += 1;
                    push_shape_diff(
                        diffs_out,
                        truncated,
                        ShapeDiff {
                            page_idx: target_idx,
                            page_name: tp.name.clone(),
                            shape_id: sid,
                            shape_name: display_shape_name(target, target_idx, ts),
                            kind: ChangeKind::Modified,
                            details,
                            bbox_in: shape_bbox_in(tp, ts).or_else(|| shape_bbox_in(bp, bs)),
                        },
                    );
                }
            }
            (None, None) => {}
        }
    }

    let guides_changed = count_guide_changes(&bp.guides, &tp.guides);
    let comments_changed = count_comment_changes(base, bp.id, target, tp.id);
    let meta_changed = page_meta_changed(bp, tp);

    if added > 0
        || removed > 0
        || modified > 0
        || guides_changed > 0
        || comments_changed > 0
        || meta_changed
    {
        pages_out.push(PageDiffSummary {
            page_idx: target_idx,
            page_name: tp.name.clone(),
            status: ChangeKind::Modified,
            added,
            removed,
            modified,
            guides_changed,
            comments_changed,
        });
    }
}

fn diff_added_page(
    target: &Diagram,
    tp: &Page,
    target_idx: usize,
    pages_out: &mut Vec<PageDiffSummary>,
    diffs_out: &mut Vec<ShapeDiff>,
    truncated: &mut bool,
) {
    let target_shapes = index_page_shapes(tp);
    let mut added = 0usize;
    for (&sid, &ts) in &target_shapes {
        added += 1;
        push_shape_diff(
            diffs_out,
            truncated,
            ShapeDiff {
                page_idx: target_idx,
                page_name: tp.name.clone(),
                shape_id: sid,
                shape_name: display_shape_name(target, target_idx, ts),
                kind: ChangeKind::Added,
                details: Vec::new(),
                bbox_in: shape_bbox_in(tp, ts),
            },
        );
    }

    let guides_changed = tp.guides.len().min(MAX_GUIDES_PER_PAGE);
    let comments_changed = target
        .comments
        .iter()
        .filter(|c| c.page_id == tp.id)
        .take(MAX_COMMENTS_PER_PAGE)
        .count();

    pages_out.push(PageDiffSummary {
        page_idx: target_idx,
        page_name: tp.name.clone(),
        status: ChangeKind::Added,
        added,
        removed: 0,
        modified: 0,
        guides_changed,
        comments_changed,
    });
}

fn diff_removed_page(
    base: &Diagram,
    bp: &Page,
    base_idx: usize,
    synthetic_idx: usize,
    pages_out: &mut Vec<PageDiffSummary>,
    diffs_out: &mut Vec<ShapeDiff>,
    truncated: &mut bool,
) {
    let base_shapes = index_page_shapes(bp);
    let mut removed = 0usize;
    for (&sid, &bs) in &base_shapes {
        removed += 1;
        push_shape_diff(
            diffs_out,
            truncated,
            ShapeDiff {
                page_idx: synthetic_idx,
                page_name: bp.name.clone(),
                shape_id: sid,
                shape_name: display_shape_name(base, base_idx, bs),
                kind: ChangeKind::Removed,
                details: Vec::new(),
                bbox_in: shape_bbox_in(bp, bs),
            },
        );
    }

    let guides_changed = bp.guides.len().min(MAX_GUIDES_PER_PAGE);
    let comments_changed = base
        .comments
        .iter()
        .filter(|c| c.page_id == bp.id)
        .take(MAX_COMMENTS_PER_PAGE)
        .count();

    pages_out.push(PageDiffSummary {
        page_idx: synthetic_idx,
        page_name: bp.name.clone(),
        status: ChangeKind::Removed,
        added: 0,
        removed,
        modified: 0,
        guides_changed,
        comments_changed,
    });
}

fn push_shape_diff(out: &mut Vec<ShapeDiff>, truncated: &mut bool, diff: ShapeDiff) {
    if out.len() >= MAX_DIFF_ENTRIES {
        *truncated = true;
        return;
    }
    out.push(diff);
}

#[allow(clippy::too_many_arguments)]
fn diff_shape_pair(
    base: &Diagram,
    bp: &Page,
    base_idx: usize,
    bs: &Shape,
    base_glue: &[NormalizedGlue],
    target: &Diagram,
    tp: &Page,
    target_idx: usize,
    ts: &Shape,
    target_glue: &[NormalizedGlue],
) -> Vec<ShapeChangeDetail> {
    let mut details = Vec::new();

    // 1. Geometry / transform bbox comparison (1e-3 in epsilon).
    let base_bb = shape_bbox_in(bp, bs);
    let target_bb = shape_bbox_in(tp, ts);
    if let (Some(b), Some(t)) = (base_bb, target_bb) {
        let bw = b[2] - b[0];
        let bh = b[3] - b[1];
        let tw = t[2] - t[0];
        let th = t[3] - t[1];
        let dx = clean_zero(t[0] - b[0]);
        let dy = clean_zero(t[1] - b[1]);
        let dw = clean_zero(tw - bw);
        let dh = clean_zero(th - bh);
        let angle_changed = !approx_eq(bs.xform.angle, ts.xform.angle, GEOM_EPS_IN);
        let flip_changed = bs.xform.flip_x != ts.xform.flip_x || bs.xform.flip_y != ts.xform.flip_y;
        if dx.abs() > GEOM_EPS_IN
            || dy.abs() > GEOM_EPS_IN
            || dw.abs() > GEOM_EPS_IN
            || dh.abs() > GEOM_EPS_IN
            || angle_changed
            || flip_changed
        {
            details.push(ShapeChangeDetail::MovedResized {
                dx_in: dx,
                dy_in: dy,
                dw_in: dw,
                dh_in: dh,
            });
        }
    } else if base_bb.is_some() != target_bb.is_some() {
        details.push(ShapeChangeDetail::MovedResized {
            dx_in: 0.0,
            dy_in: 0.0,
            dw_in: 0.0,
            dh_in: 0.0,
        });
    }

    // 2. Plain text comparison.
    let before_text = shape_plain_text(base, base_idx, bs);
    let after_text = shape_plain_text(target, target_idx, ts);
    if before_text != after_text {
        details.push(ShapeChangeDetail::TextChanged {
            before: before_text,
            after: after_text,
        });
    }

    // 3. Fill / stroke / line style comparison.
    let base_style = resolve_style(base, bs, None);
    let target_style = resolve_style(target, ts, None);
    let route_style_changed = match (bs.line_1d, ts.line_1d) {
        (Some(bl), Some(tl)) => bl.route_style != tl.route_style || bl.route_ext != tl.route_ext,
        (None, None) => false,
        _ => true,
    };
    if styles_differ(base, &base_style, target, &target_style) || route_style_changed {
        details.push(ShapeChangeDetail::StyleChanged);
    }

    // 4. ShapeProperty key-value comparison.
    let changed_keys = diff_shape_properties(bs, ts);
    if !changed_keys.is_empty() {
        details.push(ShapeChangeDetail::DataChanged { keys: changed_keys });
    }

    // 5. Connector glue endpoints comparison.
    if base_glue != target_glue {
        details.push(ShapeChangeDetail::ConnectorRewired);
    }

    // 6. Master binding comparison.
    if bs.master_id != ts.master_id || bs.master_shape_id != ts.master_shape_id {
        details.push(ShapeChangeDetail::MasterChanged);
    }

    details
}

/// Formats a deterministic, bounded (`<= MAX_DIFF_MD_BYTES`) Markdown changelog
/// suitable for architecture reviews and pull requests.
pub fn diff_summary_markdown(diff: &DiagramDiff) -> String {
    const TRUNC_NOTICE: &str = "\n... (truncated at 512 KiB limit)\n";

    let mut out = String::new();
    out.push_str("# Diagram Diff Summary\n\n");

    if diff.pages.is_empty() && diff.shape_diffs.is_empty() {
        out.push_str("No changes detected.\n");
        return out;
    }

    let total_added: usize = diff.pages.iter().fold(0usize, |acc, p| acc.saturating_add(p.added));
    let total_removed: usize = diff
        .pages
        .iter()
        .fold(0usize, |acc, p| acc.saturating_add(p.removed));
    let total_modified: usize = diff
        .pages
        .iter()
        .fold(0usize, |acc, p| acc.saturating_add(p.modified));
    let total_guides: usize = diff
        .pages
        .iter()
        .fold(0usize, |acc, p| acc.saturating_add(p.guides_changed));
    let total_comments: usize = diff
        .pages
        .iter()
        .fold(0usize, |acc, p| acc.saturating_add(p.comments_changed));

    let header = format!(
        "**Summary:** {} page(s) changed — **+{}** added, **-{}** removed, **~{}** modified, {} guide(s), {} comment(s).\n",
        diff.pages.len(),
        total_added,
        total_removed,
        total_modified,
        total_guides,
        total_comments,
    );
    if !push_bounded(&mut out, &header, TRUNC_NOTICE) {
        return out;
    }
    if diff.truncated {
        let note = format!(
            "\n> Note: shape diff entries were capped at `MAX_DIFF_ENTRIES` ({MAX_DIFF_ENTRIES}).\n"
        );
        if !push_bounded(&mut out, &note, TRUNC_NOTICE) {
            return out;
        }
    }

    let table_hdr = "\n| Page | Status | Added | Removed | Modified | Guides | Comments |\n| --- | --- | ---: | ---: | ---: | ---: | ---: |\n";
    if !push_bounded(&mut out, table_hdr, TRUNC_NOTICE) {
        return out;
    }

    for p in &diff.pages {
        let row = format!(
            "| {} | {} | {} | {} | {} | {} | {} |\n",
            escape_md_inline(&truncate_chars(&p.page_name, MAX_LABEL_CHARS)),
            p.status.as_label(),
            p.added,
            p.removed,
            p.modified,
            p.guides_changed,
            p.comments_changed,
        );
        if !push_bounded(&mut out, &row, TRUNC_NOTICE) {
            return out;
        }
    }

    // Group shape diffs by page_idx in page summary order (with fallback for any extra page_idx).
    let mut by_page: BTreeMap<usize, Vec<&ShapeDiff>> = BTreeMap::new();
    for sd in &diff.shape_diffs {
        by_page.entry(sd.page_idx).or_default().push(sd);
    }

    for p in &diff.pages {
        let Some(entries) = by_page.remove(&p.page_idx) else {
            continue;
        };
        if !emit_page_diff_section(&mut out, &p.page_name, &entries, TRUNC_NOTICE) {
            return out;
        }
    }
    for (_, entries) in by_page {
        let name = entries
            .first()
            .map(|e| e.page_name.as_str())
            .unwrap_or("Page");
        if !emit_page_diff_section(&mut out, name, &entries, TRUNC_NOTICE) {
            return out;
        }
    }

    out
}

fn emit_page_diff_section(
    out: &mut String,
    page_name: &str,
    entries: &[&ShapeDiff],
    trunc_notice: &str,
) -> bool {
    let sec_hdr = format!(
        "\n## {}\n\n",
        escape_md_inline(&truncate_chars(page_name, MAX_LABEL_CHARS))
    );
    if !push_bounded(out, &sec_hdr, trunc_notice) {
        return false;
    }
    for sd in entries {
        let line = format_shape_diff_md_line(sd);
        if !push_bounded(out, &line, trunc_notice) {
            return false;
        }
    }
    true
}

fn format_shape_diff_md_line(sd: &ShapeDiff) -> String {
    let mut line = String::new();
    let name = escape_md_inline(&truncate_chars(&sd.shape_name, MAX_LABEL_CHARS));
    let _ = write!(
        line,
        "- **[{}]** `{}` (#{})",
        sd.kind.as_label(),
        name,
        sd.shape_id
    );
    if !sd.details.is_empty() {
        line.push_str(": ");
        for (i, d) in sd.details.iter().enumerate() {
            if i > 0 {
                line.push_str("; ");
            }
            match d {
                ShapeChangeDetail::MovedResized {
                    dx_in,
                    dy_in,
                    dw_in,
                    dh_in,
                } => {
                    let _ = write!(
                        line,
                        "moved/resized (dx={dx_in:+.3}in, dy={dy_in:+.3}in, dw={dw_in:+.3}in, dh={dh_in:+.3}in)"
                    );
                }
                ShapeChangeDetail::TextChanged { before, after } => {
                    let b = escape_md_inline(&truncate_chars(before, MAX_SNIPPET_CHARS));
                    let a = escape_md_inline(&truncate_chars(after, MAX_SNIPPET_CHARS));
                    let _ = write!(line, "text \"{b}\" -> \"{a}\"");
                }
                ShapeChangeDetail::StyleChanged => {
                    line.push_str("style changed");
                }
                ShapeChangeDetail::DataChanged { keys } => {
                    let mut preview = String::new();
                    for (ki, k) in keys.iter().take(8).enumerate() {
                        if ki > 0 {
                            preview.push_str(", ");
                        }
                        preview.push_str(&escape_md_inline(&truncate_chars(k, 40)));
                    }
                    if keys.len() > 8 {
                        let _ = write!(preview, ", +{}", keys.len() - 8);
                    }
                    let _ = write!(line, "data changed [{preview}]");
                }
                ShapeChangeDetail::ConnectorRewired => {
                    line.push_str("connector rewired");
                }
                ShapeChangeDetail::MasterChanged => {
                    line.push_str("master changed");
                }
            }
        }
    }
    line.push('\n');
    line
}

/// Returns visual overlay highlight rectangles (`[x0, y0, x1, y1]` in page inches)
/// for all changed shapes on `page_idx`, including ghost boxes of removed shapes
/// from the `base` revision.
pub fn page_diff_highlights(diff: &DiagramDiff, page_idx: usize) -> Vec<DiffHighlight> {
    let mut out = Vec::new();
    for sd in diff.shape_diffs.iter().take(MAX_DIFF_ENTRIES) {
        if sd.page_idx != page_idx {
            continue;
        }
        let Some(raw) = sd.bbox_in else {
            continue;
        };
        if !raw.iter().all(|v| v.is_finite() && v.abs() <= MAX_COORD_IN) {
            continue;
        }
        let bbox_in = [
            raw[0].min(raw[2]),
            raw[1].min(raw[3]),
            raw[0].max(raw[2]),
            raw[1].max(raw[3]),
        ];
        let short_name = truncate_chars(&sd.shape_name, 48);
        let label = match sd.kind {
            ChangeKind::Added => format!("Added: {short_name}"),
            ChangeKind::Removed => format!("Removed: {short_name}"),
            ChangeKind::Modified => {
                let tags = short_detail_tags(&sd.details);
                if tags.is_empty() {
                    format!("Modified: {short_name}")
                } else {
                    format!("Modified: {short_name} ({tags})")
                }
            }
        };
        out.push(DiffHighlight {
            shape_id: sd.shape_id,
            kind: sd.kind,
            bbox_in,
            label,
        });
    }
    out
}

fn short_detail_tags(details: &[ShapeChangeDetail]) -> String {
    let mut tags = Vec::new();
    for d in details {
        let tag = match d {
            ShapeChangeDetail::MovedResized { .. } => "geometry",
            ShapeChangeDetail::TextChanged { .. } => "text",
            ShapeChangeDetail::StyleChanged => "style",
            ShapeChangeDetail::DataChanged { .. } => "data",
            ShapeChangeDetail::ConnectorRewired => "rewired",
            ShapeChangeDetail::MasterChanged => "master",
        };
        if !tags.contains(&tag) {
            tags.push(tag);
        }
    }
    tags.join(", ")
}

// ── Internal indexing & comparison helpers ───────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct NormalizedGlue {
    from_end: u8,
    from_part: i32,
    to_sheet: ShapeId,
    to_part: i32,
}

fn index_page_shapes(page: &Page) -> BTreeMap<ShapeId, &Shape> {
    let mut map = BTreeMap::new();
    for s in page.shapes.iter().take(MAX_SHAPES_PER_PAGE) {
        map.entry(s.id).or_insert(s);
    }
    map
}

fn index_connector_glue(page: &Page) -> BTreeMap<ShapeId, Vec<NormalizedGlue>> {
    let mut map: BTreeMap<ShapeId, Vec<NormalizedGlue>> = BTreeMap::new();
    for c in page.connects.iter().take(MAX_CONNECTS) {
        let from_end = classify_connect_end(c);
        map.entry(c.from_sheet).or_default().push(NormalizedGlue {
            from_end,
            from_part: c.from_part,
            to_sheet: c.to_sheet,
            to_part: c.to_part,
        });
    }
    for v in map.values_mut() {
        v.sort();
        v.dedup();
    }
    map
}

fn classify_connect_end(c: &Connect) -> u8 {
    if c.from_part == FROM_PART_BEGIN || c.from_cell.eq_ignore_ascii_case("BeginX") {
        1
    } else if c.from_part == FROM_PART_END || c.from_cell.eq_ignore_ascii_case("EndX") {
        2
    } else {
        0
    }
}

fn shape_bbox_in(page: &Page, shape: &Shape) -> Option<[f64; 4]> {
    let mut aabb = shape_page_aabb(page, shape.id)?;
    if shape.is_1d {
        if let Some(l) = shape.line_1d {
            if l.is_finite()
                && page.top_level.contains(&shape.id)
                && l.begin_x.abs() <= MAX_COORD_IN
                && l.begin_y.abs() <= MAX_COORD_IN
                && l.end_x.abs() <= MAX_COORD_IN
                && l.end_y.abs() <= MAX_COORD_IN
            {
                aabb[0] = aabb[0].min(l.begin_x).min(l.end_x);
                aabb[1] = aabb[1].min(l.begin_y).min(l.end_y);
                aabb[2] = aabb[2].max(l.begin_x).max(l.end_x);
                aabb[3] = aabb[3].max(l.begin_y).max(l.end_y);
            }
        }
    }
    if aabb.iter().all(|v| v.is_finite() && v.abs() <= MAX_COORD_IN) {
        Some([
            aabb[0].min(aabb[2]),
            aabb[1].min(aabb[3]),
            aabb[0].max(aabb[2]),
            aabb[1].max(aabb[3]),
        ])
    } else {
        None
    }
}

fn shape_plain_text(doc: &Diagram, page_idx: usize, shape: &Shape) -> String {
    if shape.text.fields.is_empty() {
        shape.text.plain_string()
    } else {
        resolve_shape_fields(doc, page_idx, shape).plain_string()
    }
}

fn display_shape_name(doc: &Diagram, page_idx: usize, shape: &Shape) -> String {
    let text = shape_plain_text(doc, page_idx, shape);
    let trimmed_text = collapse_ws(&text);
    let trimmed_name = shape.name.trim();
    let is_default_name = trimmed_name.is_empty()
        || trimmed_name == format!("Shape.{}", shape.id)
        || trimmed_name == format!("Connector.{}", shape.id);
    if !trimmed_text.is_empty() && is_default_name {
        truncate_chars(&trimmed_text, MAX_LABEL_CHARS)
    } else if !trimmed_name.is_empty() {
        truncate_chars(trimmed_name, MAX_LABEL_CHARS)
    } else if !trimmed_text.is_empty() {
        truncate_chars(&trimmed_text, MAX_LABEL_CHARS)
    } else {
        format!("Shape.{}", shape.id)
    }
}

fn diff_shape_properties(bs: &Shape, ts: &Shape) -> Vec<String> {
    let mut base_props: BTreeMap<String, &str> = BTreeMap::new();
    for p in bs.properties.iter().take(MAX_PROPS_PER_SHAPE) {
        let key = if !p.name.trim().is_empty() {
            p.name.trim()
        } else {
            p.label.trim()
        };
        if !key.is_empty() {
            base_props.insert(key.to_string(), p.value.as_str());
        }
    }
    let mut target_props: BTreeMap<String, &str> = BTreeMap::new();
    for p in ts.properties.iter().take(MAX_PROPS_PER_SHAPE) {
        let key = if !p.name.trim().is_empty() {
            p.name.trim()
        } else {
            p.label.trim()
        };
        if !key.is_empty() {
            target_props.insert(key.to_string(), p.value.as_str());
        }
    }

    let mut all_keys: BTreeSet<String> = BTreeSet::new();
    for k in base_props.keys() {
        all_keys.insert(k.clone());
    }
    for k in target_props.keys() {
        all_keys.insert(k.clone());
    }

    let mut changed = Vec::new();
    for k in all_keys {
        if base_props.get(&k) != target_props.get(&k) {
            changed.push(k);
        }
    }
    changed
}

fn resolve_col(doc: &Diagram, c: Color) -> Rgba {
    c.resolve(&doc.theme, &doc.palette)
}

fn fills_differ(base: &Diagram, bf: &Fill, target: &Diagram, tf: &Fill) -> bool {
    match (bf, tf) {
        (Fill::None, Fill::None) => false,
        (Fill::Solid(bc), Fill::Solid(tc)) => resolve_col(base, *bc) != resolve_col(target, *tc),
        (
            Fill::Linear {
                stops: bs,
                angle_deg: ba,
            },
            Fill::Linear {
                stops: ts,
                angle_deg: ta,
            },
        ) => {
            bs.len() != ts.len()
                || !approx_eq(*ba, *ta, STYLE_EPS)
                || bs.iter().zip(ts.iter()).any(|(a, b)| {
                    !approx_eq(a.pos as f64, b.pos as f64, STYLE_EPS)
                        || resolve_col(base, a.color) != resolve_col(target, b.color)
                })
        }
        (
            Fill::Radial {
                stops: bs,
                cx: bcx,
                cy: bcy,
                radius: br,
            },
            Fill::Radial {
                stops: ts,
                cx: tcx,
                cy: tcy,
                radius: tr,
            },
        ) => {
            bs.len() != ts.len()
                || !approx_eq(*bcx, *tcx, STYLE_EPS)
                || !approx_eq(*bcy, *tcy, STYLE_EPS)
                || !approx_eq(*br, *tr, STYLE_EPS)
                || bs.iter().zip(ts.iter()).any(|(a, b)| {
                    !approx_eq(a.pos as f64, b.pos as f64, STYLE_EPS)
                        || resolve_col(base, a.color) != resolve_col(target, b.color)
                })
        }
        (
            Fill::Hatch {
                pattern: bp,
                fg: bfg,
                bg: bbg,
                spacing_in: bsp,
            },
            Fill::Hatch {
                pattern: tp,
                fg: tfg,
                bg: tbg,
                spacing_in: tsp,
            },
        ) => {
            bp != tp
                || resolve_col(base, *bfg) != resolve_col(target, *tfg)
                || bbg.map(|c| resolve_col(base, c)) != tbg.map(|c| resolve_col(target, c))
                || !approx_eq(*bsp, *tsp, STYLE_EPS)
        }
        (
            Fill::Picture {
                media: bm,
                crop: bc,
            },
            Fill::Picture {
                media: tm,
                crop: tc,
            },
        ) => {
            bm != tm
                || bc
                    .iter()
                    .zip(tc.iter())
                    .any(|(a, b)| !approx_eq(*a, *b, STYLE_EPS))
        }
        _ => true,
    }
}

fn dash_differs(bd: &DashPattern, td: &DashPattern) -> bool {
    match (bd, td) {
        (DashPattern::Custom(bl, bp), DashPattern::Custom(tl, tp)) => {
            bl.len() != tl.len()
                || !approx_eq(*bp, *tp, STYLE_EPS)
                || bl
                    .iter()
                    .zip(tl.iter())
                    .any(|(a, b)| !approx_eq(*a, *b, STYLE_EPS))
        }
        _ => bd != td,
    }
}

fn strokes_differ(base: &Diagram, bs: &Stroke, target: &Diagram, ts: &Stroke) -> bool {
    let bc = bs.color.map(|c| resolve_col(base, c));
    let tc = ts.color.map(|c| resolve_col(target, c));
    bc != tc
        || !approx_eq(bs.width_pt, ts.width_pt, STYLE_EPS)
        || bs.cap != ts.cap
        || bs.join != ts.join
        || !approx_eq(bs.miter_limit, ts.miter_limit, STYLE_EPS)
        || dash_differs(&bs.dash, &ts.dash)
        || bs.begin_arrow != ts.begin_arrow
        || bs.end_arrow != ts.end_arrow
        || bs.begin_arrow_size != ts.begin_arrow_size
        || bs.end_arrow_size != ts.end_arrow_size
        || !approx_eq(bs.rounding_in, ts.rounding_in, GEOM_EPS_IN)
}

fn styles_differ(
    base: &Diagram,
    bs: &ResolvedStyle,
    target: &Diagram,
    ts: &ResolvedStyle,
) -> bool {
    if fills_differ(base, &bs.fill, target, &ts.fill) {
        return true;
    }
    if strokes_differ(base, &bs.stroke, target, &ts.stroke) {
        return true;
    }
    if !approx_eq(bs.opacity as f64, ts.opacity as f64, STYLE_EPS) {
        return true;
    }
    if bs.v_align != ts.v_align {
        return true;
    }
    if bs.text_bkgnd.map(|c| resolve_col(base, c))
        != ts.text_bkgnd.map(|c| resolve_col(target, c))
    {
        return true;
    }
    match (bs.shadow, ts.shadow) {
        (None, None) => {}
        (Some(a), Some(b)) => {
            if resolve_col(base, a.color) != resolve_col(target, b.color)
                || !approx_eq(a.offset_x_in, b.offset_x_in, GEOM_EPS_IN)
                || !approx_eq(a.offset_y_in, b.offset_y_in, GEOM_EPS_IN)
                || !approx_eq(a.blur_pt, b.blur_pt, STYLE_EPS)
                || !approx_eq(a.opacity as f64, b.opacity as f64, STYLE_EPS)
            {
                return true;
            }
        }
        _ => return true,
    }
    false
}

fn count_guide_changes(base_guides: &[Guide], target_guides: &[Guide]) -> usize {
    let mut bmap: BTreeMap<u32, Guide> = BTreeMap::new();
    for &g in base_guides.iter().take(MAX_GUIDES_PER_PAGE) {
        bmap.insert(g.id, g);
    }
    let mut tmap: BTreeMap<u32, Guide> = BTreeMap::new();
    for &g in target_guides.iter().take(MAX_GUIDES_PER_PAGE) {
        tmap.insert(g.id, g);
    }

    let mut all_ids: BTreeSet<u32> = BTreeSet::new();
    all_ids.extend(bmap.keys().copied());
    all_ids.extend(tmap.keys().copied());

    let mut changed = 0usize;
    for id in all_ids {
        match (bmap.get(&id), tmap.get(&id)) {
            (Some(bg), Some(tg)) => {
                if bg.axis != tg.axis || !approx_eq(bg.pos_in, tg.pos_in, GEOM_EPS_IN) {
                    changed += 1;
                }
            }
            _ => changed += 1,
        }
    }
    changed
}

fn count_comment_changes(
    base: &Diagram,
    base_page_id: u32,
    target: &Diagram,
    target_page_id: u32,
) -> usize {
    let mut bmap: BTreeMap<u32, &CommentEntry> = BTreeMap::new();
    for c in base
        .comments
        .iter()
        .filter(|c| c.page_id == base_page_id)
        .take(MAX_COMMENTS_PER_PAGE)
    {
        bmap.insert(c.id, c);
    }
    let mut tmap: BTreeMap<u32, &CommentEntry> = BTreeMap::new();
    for c in target
        .comments
        .iter()
        .filter(|c| c.page_id == target_page_id)
        .take(MAX_COMMENTS_PER_PAGE)
    {
        tmap.insert(c.id, c);
    }

    let mut all_ids: BTreeSet<u32> = BTreeSet::new();
    all_ids.extend(bmap.keys().copied());
    all_ids.extend(tmap.keys().copied());

    let mut changed = 0usize;
    for id in all_ids {
        match (bmap.get(&id), tmap.get(&id)) {
            (Some(bc), Some(tc)) => {
                if bc.text != tc.text
                    || bc.resolved != tc.resolved
                    || bc.shape_id != tc.shape_id
                    || !approx_eq(bc.x_in, tc.x_in, GEOM_EPS_IN)
                    || !approx_eq(bc.y_in, tc.y_in, GEOM_EPS_IN)
                {
                    changed += 1;
                }
            }
            _ => changed += 1,
        }
    }
    changed
}

fn page_meta_changed(bp: &Page, tp: &Page) -> bool {
    !approx_eq(bp.width_in, tp.width_in, GEOM_EPS_IN)
        || !approx_eq(bp.height_in, tp.height_in, GEOM_EPS_IN)
        || bp.is_background != tp.is_background
        || bp.name != tp.name
}

fn approx_eq(a: f64, b: f64, eps: f64) -> bool {
    if !a.is_finite() && !b.is_finite() {
        return true;
    }
    if !a.is_finite() || !b.is_finite() {
        return false;
    }
    (a - b).abs() <= eps
}

fn clean_zero(v: f64) -> f64 {
    if !v.is_finite() || v.abs() < 1e-12 {
        0.0
    } else {
        v
    }
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::new();
    let mut prev_ws = true;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

fn escape_md_inline(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\r' | '\n' | '\t' => out.push(' '),
            '|' => out.push_str("\\|"),
            '`' => out.push('\''),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn push_bounded(out: &mut String, chunk: &str, trunc_notice: &str) -> bool {
    if out.len().saturating_add(chunk.len()).saturating_add(trunc_notice.len())
        <= MAX_DIFF_MD_BYTES
    {
        out.push_str(chunk);
        return true;
    }
    if out.len().saturating_add(trunc_notice.len()) <= MAX_DIFF_MD_BYTES {
        out.push_str(trunc_notice);
    }
    false
}
