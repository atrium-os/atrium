//! Native review comments & annotations (`docs/spec/officina-diagram.md`).
//!
//! Provides bounded, atomic undoable CRUD operations for [`CommentEntry`] and
//! [`CommentAuthor`], page filtering, anchor resolution, and on-screen display-list
//! pin badge rendering (automatically omitted when `DrawOptions::for_print` is `true`).

use std::sync::Arc;

use officina_text::layout::{layout_para, Fonts};
use officina_text::model::{Align, CharAttrs, ParaProps, TextDoc};
use officina_text::paint::paint_para;

use crate::draw::{DrawItem, DrawPaint, DrawStroke};
use crate::geom::{apply, Affine2D, FillRule, PathStep};
use crate::model::{
    rgb, rgba, CommentAuthor, CommentEntry, DashPattern, Diagram, LineCap, LineJoin, Page, PageId,
    ShapeId, MAX_COMMENTS_PER_PAGE, MAX_COMMENT_AUTHORS, MAX_COMMENT_BYTES, MAX_NAME_BYTES,
};
use crate::ops::DiagramOp;
use crate::routing::shape_page_aabb;

/// Hard coordinate magnitude ceiling for review comment anchor coordinates (inches).
const MAX_COMMENT_COORD_IN: f64 = 1e9;
/// Cubic Bézier handle factor for a 90° circular arc.
const K_CIRCLE: f64 = 0.552_284_749_830_793_6;
/// On-screen review pin badge radius in points.
const PIN_RADIUS_PT: f64 = 8.5;
/// Viewport culling padding around a pin anchor in inches.
const PIN_CULL_PAD_IN: f64 = 0.35;

/// Returns all review comments anchored on `page_id` in deterministic document order.
pub fn page_comments(doc: &Diagram, page_id: PageId) -> Vec<&CommentEntry> {
    doc.comments
        .iter()
        .filter(|c| c.page_id == page_id)
        .take(MAX_COMMENTS_PER_PAGE)
        .collect()
}

/// Looks up a [`CommentAuthor`] by `author_id`.
pub fn find_author(doc: &Diagram, author_id: u32) -> Option<&CommentAuthor> {
    doc.comment_authors.iter().find(|a| a.id == author_id)
}

/// Resolves the Visio page-space anchor `(x_in, y_in)` (bottom-left Y-up inches) for `comment`.
///
/// When `comment.shape_id` references an existing shape on `page`, pins to the shape's
/// visual top-left corner (`(x0, y1)`); otherwise uses `(comment.x_in, comment.y_in)`.
pub fn comment_anchor_in(page: &Page, comment: &CommentEntry) -> Option<(f64, f64)> {
    if let Some(sid) = comment.shape_id {
        if let Some(aabb) = shape_page_aabb(page, sid) {
            let x = aabb[0];
            let y = aabb[3];
            if x.is_finite()
                && y.is_finite()
                && x.abs() <= MAX_COMMENT_COORD_IN
                && y.abs() <= MAX_COMMENT_COORD_IN
            {
                return Some((x, y));
            }
        }
    }
    if comment.x_in.is_finite()
        && comment.y_in.is_finite()
        && comment.x_in.abs() <= MAX_COMMENT_COORD_IN
        && comment.y_in.abs() <= MAX_COMMENT_COORD_IN
    {
        Some((comment.x_in, comment.y_in))
    } else {
        None
    }
}

/// Builds an atomic undoable transaction that adds a new review comment on `page_id`,
/// reusing an existing matching [`CommentAuthor`] or creating one if needed.
///
/// Returns `(new_comment_id, ops)`.
#[allow(clippy::too_many_arguments)]
pub fn add_comment_ops(
    doc: &Diagram,
    page_id: PageId,
    shape_id: Option<ShapeId>,
    author_name: &str,
    author_initials: &str,
    x_in: f64,
    y_in: f64,
    date_iso: &str,
    text: &str,
) -> Result<(u32, Vec<DiagramOp>), String> {
    let Some(page) = doc.page(page_id) else {
        return Err(format!("page {page_id} not found"));
    };
    if let Some(sid) = shape_id {
        if page.shape(sid).is_none() {
            return Err(format!("shape {sid} not found on page {page_id}"));
        }
    }
    if !x_in.is_finite()
        || !y_in.is_finite()
        || x_in.abs() > MAX_COMMENT_COORD_IN
        || y_in.abs() > MAX_COMMENT_COORD_IN
    {
        return Err("comment coordinates must be finite and within bounds".into());
    }
    if text.len() > MAX_COMMENT_BYTES {
        return Err(format!(
            "comment text exceeds MAX_COMMENT_BYTES ({} > {})",
            text.len(),
            MAX_COMMENT_BYTES
        ));
    }
    if date_iso.len() > MAX_NAME_BYTES {
        return Err(format!(
            "comment date_iso exceeds MAX_NAME_BYTES ({} > {})",
            date_iso.len(),
            MAX_NAME_BYTES
        ));
    }
    let clean_name = author_name.trim();
    if clean_name.len() > MAX_NAME_BYTES {
        return Err(format!(
            "author name exceeds MAX_NAME_BYTES ({} > {})",
            clean_name.len(),
            MAX_NAME_BYTES
        ));
    }
    let derived_initials = if author_initials.trim().is_empty() {
        derive_initials(clean_name)
    } else {
        author_initials.trim().to_string()
    };
    if derived_initials.len() > MAX_NAME_BYTES {
        return Err(format!(
            "author initials exceed MAX_NAME_BYTES ({} > {})",
            derived_initials.len(),
            MAX_NAME_BYTES
        ));
    }

    let page_count = doc.comments.iter().filter(|c| c.page_id == page_id).count();
    if page_count >= MAX_COMMENTS_PER_PAGE {
        return Err(format!(
            "page {page_id} reached MAX_COMMENTS_PER_PAGE ({MAX_COMMENTS_PER_PAGE})"
        ));
    }

    let max_comment_id = doc.comments.iter().map(|c| c.id).max().unwrap_or(0);
    let max_author_id = doc.comment_authors.iter().map(|a| a.id).max().unwrap_or(0);
    let mut next_id = doc
        .next_id
        .max(1)
        .max(max_comment_id.saturating_add(1))
        .max(max_author_id.saturating_add(1));

    let mut ops = Vec::new();
    let author_id = if let Some(existing) = doc
        .comment_authors
        .iter()
        .find(|a| a.name == clean_name && (author_initials.trim().is_empty() || a.initials == derived_initials))
    {
        existing.id
    } else {
        if doc.comment_authors.len() >= MAX_COMMENT_AUTHORS {
            return Err(format!(
                "document reached MAX_COMMENT_AUTHORS ({MAX_COMMENT_AUTHORS})"
            ));
        }
        let aid = next_id;
        next_id = next_id.saturating_add(1);
        ops.push(DiagramOp::SetCommentAuthor {
            author: CommentAuthor {
                id: aid,
                name: clean_name.to_string(),
                initials: derived_initials,
            },
        });
        aid
    };

    let comment_id = next_id;
    next_id = next_id.saturating_add(1);
    ops.push(DiagramOp::SetNextId { next_id });
    ops.push(DiagramOp::AddComment {
        index: doc.comments.len(),
        comment: CommentEntry {
            id: comment_id,
            page_id,
            shape_id,
            author_id,
            x_in,
            y_in,
            date_iso: date_iso.to_string(),
            text: text.to_string(),
            resolved: false,
        },
    });
    Ok((comment_id, ops))
}

/// Builds an undoable transaction editing the body text of `comment_id`.
pub fn edit_comment_ops(
    doc: &Diagram,
    comment_id: u32,
    new_text: &str,
) -> Result<Vec<DiagramOp>, String> {
    if new_text.len() > MAX_COMMENT_BYTES {
        return Err(format!(
            "comment text exceeds MAX_COMMENT_BYTES ({} > {})",
            new_text.len(),
            MAX_COMMENT_BYTES
        ));
    }
    if !doc.comments.iter().any(|c| c.id == comment_id) {
        return Err(format!("comment {comment_id} not found"));
    }
    Ok(vec![DiagramOp::EditComment {
        comment_id,
        text: new_text.to_string(),
    }])
}

/// Builds an undoable transaction toggling the `resolved` flag of `comment_id`.
pub fn toggle_comment_resolved_ops(
    doc: &Diagram,
    comment_id: u32,
) -> Result<Vec<DiagramOp>, String> {
    let Some(c) = doc.comments.iter().find(|c| c.id == comment_id) else {
        return Err(format!("comment {comment_id} not found"));
    };
    Ok(vec![DiagramOp::SetCommentResolved {
        comment_id,
        resolved: !c.resolved,
    }])
}

/// Builds an undoable transaction deleting `comment_id`.
pub fn delete_comment_ops(doc: &Diagram, comment_id: u32) -> Result<Vec<DiagramOp>, String> {
    if !doc.comments.iter().any(|c| c.id == comment_id) {
        return Err(format!("comment {comment_id} not found"));
    }
    Ok(vec![DiagramOp::DeleteComment { comment_id }])
}

fn derive_initials(name: &str) -> String {
    let mut out = String::new();
    for word in name.split_whitespace().take(3) {
        if let Some(ch) = word.chars().next() {
            for up in ch.to_uppercase() {
                out.push(up);
            }
        }
    }
    if out.is_empty() {
        out.push('?');
    }
    out
}

/// Lowers on-screen review comment pin badges (`1`, `2`, ...) for `page` into `out`.
///
/// Invoked by [`crate::draw::draw_page_in_viewport`] only when `!opts.for_print` so
/// print, PDF, and SVG print exports never include review chrome.
pub(crate) fn lower_page_comment_pins(
    doc: &Diagram,
    page: &Page,
    page_to_pt: &Affine2D,
    viewport_in: Option<[f64; 4]>,
    fonts: &dyn Fonts,
    out: &mut Vec<DrawItem>,
) {
    let mut display_num = 0usize;
    for comment in doc.comments.iter().filter(|c| c.page_id == page.id) {
        if display_num >= MAX_COMMENTS_PER_PAGE {
            break;
        }
        display_num += 1;

        let Some((ax_in, ay_in)) = comment_anchor_in(page, comment) else {
            continue;
        };
        if let Some(vp) = viewport_in {
            if ax_in + PIN_CULL_PAD_IN < vp[0]
                || ax_in - PIN_CULL_PAD_IN > vp[2]
                || ay_in + PIN_CULL_PAD_IN < vp[1]
                || ay_in - PIN_CULL_PAD_IN > vp[3]
            {
                continue;
            }
        }

        let (cx, cy) = apply(page_to_pt, ax_in, ay_in);
        if !cx.is_finite() || !cy.is_finite() {
            continue;
        }

        let r = PIN_RADIUS_PT;
        let fill_col = if comment.resolved {
            rgb(0x16, 0xA3, 0x4A) // emerald green for resolved
        } else {
            rgb(0xF5, 0x9E, 0x0B) // warm amber for open
        };
        let border_col = if comment.resolved {
            rgb(0x15, 0x80, 0x3D)
        } else {
            rgb(0xB4, 0x53, 0x09)
        };

        // Subtle soft shadow behind badge for crisp contrast over arbitrary shapes.
        out.push(DrawItem::Path {
            shape_id: None,
            steps: pin_badge_steps(cx + 0.8, cy + 1.2, r),
            fill_rule: FillRule::NonZero,
            fill: Some(DrawPaint::Solid(rgba(0x0F, 0x17, 0x2A, 0x38))),
            stroke: None,
        });

        // Main circular pin badge with subtle pointer tail and crisp white ring.
        out.push(DrawItem::Path {
            shape_id: None,
            steps: pin_badge_steps(cx, cy, r),
            fill_rule: FillRule::NonZero,
            fill: Some(DrawPaint::Solid(fill_col)),
            stroke: Some(DrawStroke {
                color: rgb(0xFF, 0xFF, 0xFF),
                width_pt: 1.5,
                cap: LineCap::Round,
                join: LineJoin::Round,
                miter_limit: 4.0,
                dash: DashPattern::Solid,
            }),
        });

        // Thin outer hairline so white ring stays legible on white page canvas.
        out.push(DrawItem::Path {
            shape_id: None,
            steps: pin_badge_steps(cx, cy, r + 0.75),
            fill_rule: FillRule::NonZero,
            fill: None,
            stroke: Some(DrawStroke {
                color: border_col,
                width_pt: 0.65,
                cap: LineCap::Round,
                join: LineJoin::Round,
                miter_limit: 4.0,
                dash: DashPattern::Solid,
            }),
        });

        // Crisp bold white 1-based badge number (`1`, `2`, ...).
        emit_pin_number(
            comment.shape_id.unwrap_or(0),
            display_num,
            cx,
            cy,
            r,
            fonts,
            out,
        );
    }
}

/// Teardrop / circular review pin badge centered at `(cx, cy)` with radius `r` (points, Y-down).
fn pin_badge_steps(cx: f64, cy: f64, r: f64) -> Vec<PathStep> {
    let k = K_CIRCLE * r;
    vec![
        PathStep::MoveTo(cx, cy - r),
        PathStep::CubicTo(cx + k, cy - r, cx + r, cy - k, cx + r, cy),
        PathStep::CubicTo(cx + r, cy + k, cx + k, cy + r, cx, cy + r),
        // Small pointer beak at bottom-left for unmistakable map/review-pin silhouette.
        PathStep::LineTo(cx - r * 0.92, cy + r * 0.92),
        PathStep::LineTo(cx - r, cy),
        PathStep::CubicTo(cx - r, cy - k, cx - k, cy - r, cx, cy - r),
        PathStep::Close,
    ]
}

fn emit_pin_number(
    shape_id: ShapeId,
    num: usize,
    cx_pt: f64,
    cy_pt: f64,
    r_pt: f64,
    fonts: &dyn Fonts,
    out: &mut Vec<DrawItem>,
) {
    let label = num.to_string();
    let font_pt: f64 = if num >= 100 { 6.5 } else if num >= 10 { 7.5 } else { 8.5 };
    let mut tdoc = TextDoc::new();
    let attr = tdoc.attrs.intern(CharAttrs {
        bold: Some(true),
        size: Some((font_pt * 2.0).round() as u16),
        color: Some(0xFF_FF_FF),
        family: Some(Arc::from("IBM Plex Sans")),
        ..CharAttrs::default()
    });
    let bi = tdoc.push_para(&label, 0, vec![(0, attr)]);
    tdoc.blocks.update(bi, |b| {
        if let Some(p) = b.as_para_mut() {
            p.props = ParaProps {
                align: Some(Align::Center),
                ..ParaProps::default()
            };
        }
    });

    let box_w_pt = r_pt * 2.0;
    let box_h_pt = r_pt * 2.0;
    let lu = officina_text::LU as f64;
    let width_lu = (box_w_pt * lu).round().max(lu) as i64;
    let avail_h_lu = (box_h_pt * lu).round().max(lu) as i64;

    let Some(para) = tdoc.para(bi) else {
        return;
    };
    let pl = layout_para(&tdoc, para, width_lu, fonts);
    let dy_lu = (avail_h_lu - pl.height) / 2;
    let mut items = Vec::new();
    paint_para(&mut items, &tdoc, fonts, &pl, &para.text, 0, dy_lu, None);
    if items.is_empty() {
        return;
    }

    let inv_lu = 1.0 / lu;
    let xf: Affine2D = [inv_lu, 0.0, 0.0, inv_lu, cx_pt - r_pt, cy_pt - r_pt];
    out.push(DrawItem::Text {
        shape_id,
        xf,
        items,
        plain_text: label,
    });
}
