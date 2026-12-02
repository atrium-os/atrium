//! Deterministic read-only Visio Diagram Validation Engine and atomic auto-fixers.
//!
//! Validates a [`Diagram`] or single [`Page`] against configurable [`RuleSet`]s
//! (Flowchart, Integrity, ReviewReadiness, All), strictly bounded to
//! [`MAX_VALIDATION_ISSUES`] issues and bounded pair checks so 2,000-shape pages
//! remain fast (< 5 ms).

use std::collections::{BTreeMap, BTreeSet};

use crate::comments::page_comments;
use crate::dimension::CELL_DIM_KIND;
use crate::model::{
    Cell, CellVal, Diagram, Fill, GeomRow, GeomSection, Page, Shape, ShapeId, ShapeKind,
    StructureKind, FROM_PART_BEGIN, FROM_PART_END, MAX_CONNECTS, MAX_GROUP_DEPTH,
    MAX_SHAPES_PER_PAGE,
};
use crate::ops::DiagramOp;
use crate::routing::shape_page_aabb;
use crate::shapesheet::{resolve_geoms, resolve_shape_fields, resolve_style};

/// Hard ceiling on total [`ValidationIssue`]s returned by a single validation run.
pub const MAX_VALIDATION_ISSUES: usize = 1_024;

/// Hard budget on overlap pair checks per page so hostile stacked pages stay strictly bounded.
const MAX_OVERLAP_PAIR_CHECKS: usize = 200_000;

/// Per-shape active-sweep pair cap for overlap checks so N coincident shapes stay O(N).
const MAX_OVERLAP_CHECKS_PER_SHAPE: usize = 64;

/// Overlap threshold as a fraction of the smaller shape's area (`> 60%`).
const OVERLAP_RATIO_THRESHOLD: f64 = 0.60;

/// Small geometric tolerance in inches for boundary comparisons.
const BOUNDS_EPS_IN: f64 = 1e-6;

/// Issue severity reported by the diagram validator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Severity {
    Error,
    Warning,
    Info,
}

/// Rule group selector for [`validate_diagram`] and [`validate_page`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RuleSet {
    All,
    Flowchart,
    Integrity,
    ReviewReadiness,
}

impl RuleSet {
    fn includes_flowchart(self) -> bool {
        matches!(self, RuleSet::All | RuleSet::Flowchart)
    }

    fn includes_integrity(self) -> bool {
        matches!(self, RuleSet::All | RuleSet::Integrity)
    }

    fn includes_review(self) -> bool {
        matches!(self, RuleSet::All | RuleSet::ReviewReadiness)
    }
}

/// One deterministic validation finding on a diagram page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationIssue {
    pub rule_id: &'static str,
    pub severity: Severity,
    pub page_idx: usize,
    pub shape_id: Option<ShapeId>,
    pub comment_id: Option<u32>,
    pub message: String,
    pub can_autofix: bool,
}

/// Validates every page of `doc` deterministically under `rules`, capped at
/// [`MAX_VALIDATION_ISSUES`].
pub fn validate_diagram(doc: &Diagram, rules: RuleSet) -> Vec<ValidationIssue> {
    let mut issues = Vec::new();
    for page_idx in 0..doc.pages.len() {
        if issues.len() >= MAX_VALIDATION_ISSUES {
            break;
        }
        validate_page_into(doc, page_idx, rules, &mut issues);
    }
    issues
}

/// Validates a single page (`doc.pages[page_idx]`) deterministically under `rules`,
/// capped at [`MAX_VALIDATION_ISSUES`].
pub fn validate_page(doc: &Diagram, page_idx: usize, rules: RuleSet) -> Vec<ValidationIssue> {
    let mut issues = Vec::new();
    validate_page_into(doc, page_idx, rules, &mut issues);
    issues
}

fn push_issue(out: &mut Vec<ValidationIssue>, issue: ValidationIssue) -> bool {
    if out.len() >= MAX_VALIDATION_ISSUES {
        return false;
    }
    out.push(issue);
    true
}

fn validate_page_into(
    doc: &Diagram,
    page_idx: usize,
    rules: RuleSet,
    out: &mut Vec<ValidationIssue>,
) {
    let Some(page) = doc.pages.get(page_idx) else {
        return;
    };

    // Deterministic ordered list of top-level shapes (capped at MAX_SHAPES_PER_PAGE).
    let mut ordered_top: Vec<ShapeId> = Vec::with_capacity(page.top_level.len().min(MAX_SHAPES_PER_PAGE));
    let mut seen_top: BTreeSet<ShapeId> = BTreeSet::new();
    for &sid in &page.top_level {
        if ordered_top.len() >= MAX_SHAPES_PER_PAGE {
            break;
        }
        if seen_top.insert(sid) {
            ordered_top.push(sid);
        }
    }

    // Map every shape (including group descendants) to its top-level root shape ID.
    let mut shape_to_top: BTreeMap<ShapeId, ShapeId> = BTreeMap::new();
    for &sid in &ordered_top {
        shape_to_top.insert(sid, sid);
        if let Some(s) = page.shape(sid) {
            if s.kind == ShapeKind::Group {
                map_group_descendants(page, s, sid, 0, &mut shape_to_top);
            }
        }
    }

    // 1. Flowchart rules (foreground pages only).
    if rules.includes_flowchart() && !page.is_background && out.len() < MAX_VALIDATION_ISSUES {
        check_flowchart_rules(doc, page, page_idx, &ordered_top, &shape_to_top, out);
    }

    // 2. Integrity rules (bounds, overlap, ShapeSheet formula errors).
    if rules.includes_integrity() && out.len() < MAX_VALIDATION_ISSUES {
        check_out_of_bounds(page, page_idx, &ordered_top, out);
        if !page.is_background && out.len() < MAX_VALIDATION_ISSUES {
            check_shape_overlaps(doc, page, page_idx, &ordered_top, out);
        }
        if out.len() < MAX_VALIDATION_ISSUES {
            check_shapesheet_formula_errors(page, page_idx, out);
        }
    }

    // 3. Review-readiness rules (blank labels on foreground pages, unresolved comments).
    if rules.includes_review() && out.len() < MAX_VALIDATION_ISSUES {
        if !page.is_background {
            check_empty_labels(doc, page, page_idx, &ordered_top, out);
        }
        if out.len() < MAX_VALIDATION_ISSUES {
            check_unresolved_comments(doc, page, page_idx, out);
        }
    }
}

// ── Flowchart rules ──────────────────────────────────────────────────────────

struct ConnectorEndpoints {
    id: ShapeId,
    begin_to: Option<ShapeId>,
    end_to: Option<ShapeId>,
}

fn check_flowchart_rules(
    doc: &Diagram,
    page: &Page,
    page_idx: usize,
    ordered_top: &[ShapeId],
    shape_to_top: &BTreeMap<ShapeId, ShapeId>,
    out: &mut Vec<ValidationIssue>,
) {
    // Index connects by connector `from_sheet` once in O(|connects|).
    let mut begin_map: BTreeMap<ShapeId, ShapeId> = BTreeMap::new();
    let mut end_map: BTreeMap<ShapeId, ShapeId> = BTreeMap::new();
    for c in page.connects.iter().take(MAX_CONNECTS) {
        if page.shape(c.to_sheet).is_none() {
            continue;
        }
        if c.from_part == FROM_PART_BEGIN || c.from_cell.eq_ignore_ascii_case("BeginX") {
            begin_map.entry(c.from_sheet).or_insert(c.to_sheet);
        } else if c.from_part == FROM_PART_END || c.from_cell.eq_ignore_ascii_case("EndX") {
            end_map.entry(c.from_sheet).or_insert(c.to_sheet);
        }
    }

    let mut connectors: Vec<ConnectorEndpoints> = Vec::new();
    let mut connected_shapes: BTreeSet<ShapeId> = BTreeSet::new();
    // Map decision/source shape -> list of outgoing connector IDs.
    let mut outgoing_by_shape: BTreeMap<ShapeId, Vec<ShapeId>> = BTreeMap::new();

    for &sid in ordered_top {
        let Some(s) = page.shape(sid) else {
            continue;
        };
        if !is_visible_on_page(page, s) || s.kind == ShapeKind::Guide {
            continue;
        }
        if !s.is_1d || is_dimension_line(s) {
            continue;
        }

        let raw_begin = begin_map.get(&sid).copied();
        let raw_end = end_map.get(&sid).copied();
        let begin_top = raw_begin.map(|t| shape_to_top.get(&t).copied().unwrap_or(t));
        let end_top = raw_end.map(|t| shape_to_top.get(&t).copied().unwrap_or(t));

        if let Some(bt) = begin_top {
            connected_shapes.insert(bt);
        }
        if let Some(et) = end_top {
            connected_shapes.insert(et);
        }

        // Determine visual outgoing direction for decision outdegree checks.
        let style = resolve_style(doc, s, None);
        let reverse_only = style.stroke.begin_arrow > 0 && style.stroke.end_arrow == 0;
        let both_arrows = style.stroke.begin_arrow > 0 && style.stroke.end_arrow > 0;
        if reverse_only {
            if let Some(et) = end_top {
                outgoing_by_shape.entry(et).or_default().push(sid);
            }
        } else {
            if let Some(bt) = begin_top {
                outgoing_by_shape.entry(bt).or_default().push(sid);
            }
            if both_arrows {
                if let Some(et) = end_top {
                    if Some(et) != begin_top {
                        outgoing_by_shape.entry(et).or_default().push(sid);
                    }
                }
            }
        }

        connectors.push(ConnectorEndpoints {
            id: sid,
            begin_to: begin_top,
            end_to: end_top,
        });
    }

    // Rule: FLOW_UNCONNECTED_CONNECTOR & FLOW_SELF_LOOP
    for conn in &connectors {
        if out.len() >= MAX_VALIDATION_ISSUES {
            return;
        }
        match (conn.begin_to, conn.end_to) {
            (None, None) => {
                if !push_issue(
                    out,
                    ValidationIssue {
                        rule_id: "FLOW_UNCONNECTED_CONNECTOR",
                        severity: Severity::Warning,
                        page_idx,
                        shape_id: Some(conn.id),
                        comment_id: None,
                        message: format!(
                            "Connector #{} is not glued at either Begin or End.",
                            conn.id
                        ),
                        can_autofix: false,
                    },
                ) {
                    return;
                }
            }
            (None, Some(_)) => {
                if !push_issue(
                    out,
                    ValidationIssue {
                        rule_id: "FLOW_UNCONNECTED_CONNECTOR",
                        severity: Severity::Warning,
                        page_idx,
                        shape_id: Some(conn.id),
                        comment_id: None,
                        message: format!(
                            "Connector #{} has an unglued Begin endpoint.",
                            conn.id
                        ),
                        can_autofix: false,
                    },
                ) {
                    return;
                }
            }
            (Some(_), None) => {
                if !push_issue(
                    out,
                    ValidationIssue {
                        rule_id: "FLOW_UNCONNECTED_CONNECTOR",
                        severity: Severity::Warning,
                        page_idx,
                        shape_id: Some(conn.id),
                        comment_id: None,
                        message: format!(
                            "Connector #{} has an unglued End endpoint.",
                            conn.id
                        ),
                        can_autofix: false,
                    },
                ) {
                    return;
                }
            }
            (Some(src), Some(dst)) => {
                if src == dst
                    && !push_issue(
                        out,
                        ValidationIssue {
                            rule_id: "FLOW_SELF_LOOP",
                            severity: Severity::Warning,
                            page_idx,
                            shape_id: Some(conn.id),
                            comment_id: None,
                            message: format!(
                                "Connector #{} loops from shape #{} back onto itself.",
                                conn.id, src
                            ),
                            can_autofix: false,
                        },
                    )
                {
                    return;
                }
            }
        }
    }

    let has_any_connector = !connectors.is_empty();

    // Rules: FLOW_ORPHAN_SHAPE & FLOW_DECISION_OUTDEGREE
    for &sid in ordered_top {
        if out.len() >= MAX_VALIDATION_ISSUES {
            return;
        }
        let Some(s) = page.shape(sid) else {
            continue;
        };
        if !is_visible_on_page(page, s) || s.is_1d || s.kind == ShapeKind::Guide {
            continue;
        }

        // FLOW_ORPHAN_SHAPE
        if has_any_connector
            && !is_orphan_exempt(doc, s)
            && !connected_shapes.contains(&sid)
            && !push_issue(
                out,
                ValidationIssue {
                    rule_id: "FLOW_ORPHAN_SHAPE",
                    severity: Severity::Warning,
                    page_idx,
                    shape_id: Some(sid),
                    comment_id: None,
                    message: format!(
                        "Shape #{} ('{}') has no connectors attached.",
                        sid,
                        display_shape_name(doc, page, page_idx, s)
                    ),
                    can_autofix: false,
                },
            )
        {
            return;
        }

        // FLOW_DECISION_OUTDEGREE
        if matches!(s.structure.kind, StructureKind::None)
            && !matches!(s.kind, ShapeKind::Foreign { .. })
            && is_decision_shape(doc, s)
        {
            let outgoing = outgoing_by_shape.get(&sid).map(Vec::as_slice).unwrap_or(&[]);
            if outgoing.len() < 2 {
                if !push_issue(
                    out,
                    ValidationIssue {
                        rule_id: "FLOW_DECISION_OUTDEGREE",
                        severity: Severity::Warning,
                        page_idx,
                        shape_id: Some(sid),
                        comment_id: None,
                        message: format!(
                            "Decision shape #{} has {} outgoing connector(s); expected at least 2.",
                            sid,
                            outgoing.len()
                        ),
                        can_autofix: false,
                    },
                ) {
                    return;
                }
            } else {
                let unlabeled: Vec<ShapeId> = outgoing
                    .iter()
                    .copied()
                    .filter(|&cid| {
                        page.shape(cid).is_some_and(|c| {
                            resolve_shape_fields(doc, page_idx, c)
                                .plain_string()
                                .trim()
                                .is_empty()
                        })
                    })
                    .collect();
                if !unlabeled.is_empty()
                    && !push_issue(
                        out,
                        ValidationIssue {
                            rule_id: "FLOW_DECISION_OUTDEGREE",
                            severity: Severity::Warning,
                            page_idx,
                            shape_id: Some(sid),
                            comment_id: None,
                            message: format!(
                                "Decision shape #{} has {} unlabeled outgoing branch(es).",
                                sid,
                                unlabeled.len()
                            ),
                            can_autofix: false,
                        },
                    )
                {
                    return;
                }
            }
        }
    }
}

// ── Integrity rules ──────────────────────────────────────────────────────────

fn is_completely_out_of_page_bounds(aabb: [f64; 4], page_w: f64, page_h: f64) -> bool {
    let [x0, y0, x1, y1] = aabb;
    if !x0.is_finite() || !y0.is_finite() || !x1.is_finite() || !y1.is_finite() {
        return true;
    }
    x1 < -BOUNDS_EPS_IN
        || x0 > page_w + BOUNDS_EPS_IN
        || y1 < -BOUNDS_EPS_IN
        || y0 > page_h + BOUNDS_EPS_IN
}

fn check_out_of_bounds(
    page: &Page,
    page_idx: usize,
    ordered_top: &[ShapeId],
    out: &mut Vec<ValidationIssue>,
) {
    if !page.width_in.is_finite()
        || !page.height_in.is_finite()
        || page.width_in <= 0.0
        || page.height_in <= 0.0
    {
        return;
    }
    for &sid in ordered_top {
        if out.len() >= MAX_VALIDATION_ISSUES {
            return;
        }
        let Some(s) = page.shape(sid) else {
            continue;
        };
        if !is_visible_on_page(page, s) || s.kind == ShapeKind::Guide {
            continue;
        }
        let Some(aabb) = shape_page_aabb(page, sid) else {
            continue;
        };
        if is_completely_out_of_page_bounds(aabb, page.width_in, page.height_in)
            && !push_issue(
                out,
                ValidationIssue {
                    rule_id: "SHAPE_OUT_OF_PAGE_BOUNDS",
                    severity: Severity::Warning,
                    page_idx,
                    shape_id: Some(sid),
                    comment_id: None,
                    message: format!(
                        "Shape #{} lies completely outside page bounds ({:.2} x {:.2} in).",
                        sid, page.width_in, page.height_in
                    ),
                    can_autofix: true,
                },
            )
        {
            return;
        }
    }
}

struct OverlapCandidate {
    id: ShapeId,
    owner: Option<ShapeId>,
    aabb: [f64; 4],
    area: f64,
}

fn check_shape_overlaps(
    doc: &Diagram,
    page: &Page,
    page_idx: usize,
    ordered_top: &[ShapeId],
    out: &mut Vec<ValidationIssue>,
) {
    // Map each member shape to its immediate container/swimlane/list owner so we
    // compare only sibling shapes sharing the same owner (both unowned or same owner).
    let mut owner_of: BTreeMap<ShapeId, ShapeId> = BTreeMap::new();
    for &sid in ordered_top {
        if let Some(s) = page.shape(sid) {
            if is_container_structure(&s.structure.kind) {
                for &mid in s.structure.members.iter().take(MAX_SHAPES_PER_PAGE) {
                    if mid != sid {
                        owner_of.entry(mid).or_insert(sid);
                    }
                }
            }
        }
    }

    let mut candidates: Vec<OverlapCandidate> = Vec::new();
    for &sid in ordered_top {
        let Some(s) = page.shape(sid) else {
            continue;
        };
        if !is_visible_on_page(page, s)
            || s.is_1d
            || s.kind == ShapeKind::Guide
            || !matches!(s.structure.kind, StructureKind::None)
            || is_dimension_line(s)
            || is_title_block(doc, s)
        {
            continue;
        }
        let Some(aabb) = shape_page_aabb(page, sid) else {
            continue;
        };
        if !aabb.iter().all(|v| v.is_finite()) {
            continue;
        }
        let w = aabb[2] - aabb[0];
        let h = aabb[3] - aabb[1];
        let area = w * h;
        if !area.is_finite() || area <= 1e-6 {
            continue;
        }
        candidates.push(OverlapCandidate {
            id: sid,
            owner: owner_of.get(&sid).copied(),
            aabb,
            area,
        });
    }

    if candidates.len() < 2 {
        return;
    }

    // Sort by owner, then by left X (`aabb[0]`), then by ShapeId for deterministic sweep-line.
    candidates.sort_by(|a, b| {
        a.owner
            .cmp(&b.owner)
            .then_with(|| a.aabb[0].total_cmp(&b.aabb[0]))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut active: Vec<usize> = Vec::new();
    let mut total_checks: usize = 0;

    for i in 0..candidates.len() {
        if out.len() >= MAX_VALIDATION_ISSUES || total_checks >= MAX_OVERLAP_PAIR_CHECKS {
            break;
        }
        let cur = &candidates[i];
        // Prune shapes from different owner or whose right edge is left of `cur.aabb[0]`.
        active.retain(|&idx| {
            let other = &candidates[idx];
            other.owner == cur.owner && other.aabb[2] > cur.aabb[0]
        });

        let mut per_shape_checks: usize = 0;
        for &j in &active {
            if out.len() >= MAX_VALIDATION_ISSUES
                || total_checks >= MAX_OVERLAP_PAIR_CHECKS
                || per_shape_checks >= MAX_OVERLAP_CHECKS_PER_SHAPE
            {
                break;
            }
            total_checks += 1;
            per_shape_checks += 1;

            let other = &candidates[j];
            // Quick Y-axis rejection.
            if other.aabb[3] <= cur.aabb[1] || cur.aabb[3] <= other.aabb[1] {
                continue;
            }
            let ix = (cur.aabb[2].min(other.aabb[2]) - cur.aabb[0].max(other.aabb[0])).max(0.0);
            let iy = (cur.aabb[3].min(other.aabb[3]) - cur.aabb[1].max(other.aabb[1])).max(0.0);
            let inter = ix * iy;
            let min_area = cur.area.min(other.area);
            if min_area > 0.0 && inter > OVERLAP_RATIO_THRESHOLD * min_area {
                let (lo, hi) = if cur.id < other.id {
                    (cur.id, other.id)
                } else {
                    (other.id, cur.id)
                };
                let pct = ((inter / min_area) * 100.0).round().clamp(0.0, 100.0);
                if !push_issue(
                    out,
                    ValidationIssue {
                        rule_id: "SHAPE_OVERLAP",
                        severity: Severity::Warning,
                        page_idx,
                        shape_id: Some(lo),
                        comment_id: None,
                        message: format!(
                            "Shapes #{} and #{} overlap by {:.0}% of the smaller shape's area.",
                            lo, hi, pct
                        ),
                        can_autofix: false,
                    },
                ) {
                    return;
                }
            }
        }
        active.push(i);
    }
}

fn cell_error_reason(cell: &Cell) -> Option<String> {
    if cell.del {
        return None;
    }
    if let Some(err) = &cell.err {
        let trimmed = err.trim();
        return Some(if trimmed.is_empty() {
            "#ERR".to_string()
        } else {
            trimmed.to_string()
        });
    }
    match &cell.val {
        CellVal::Num(v) if !v.is_finite() => Some("#NUM!".to_string()),
        CellVal::Str(s) => {
            let trimmed = s.trim();
            if is_formula_error_token(trimmed) {
                Some(trimmed.to_string())
            } else {
                None
            }
        }
        _ => None,
    }
}

fn is_formula_error_token(s: &str) -> bool {
    matches!(
        s,
        "#REF!"
            | "#DIV/0!"
            | "#VALUE!"
            | "#NAME?"
            | "#N/A"
            | "#NUM!"
            | "#NULL!"
            | "#ERR"
            | "#ERR!"
            | "#CYCLE!"
    )
}

fn check_shapesheet_formula_errors(page: &Page, page_idx: usize, out: &mut Vec<ValidationIssue>) {
    // Check page-level cells deterministically (BTreeMap iteration order).
    for (cell_name, cell) in &page.cells {
        if out.len() >= MAX_VALIDATION_ISSUES {
            return;
        }
        if let Some(reason) = cell_error_reason(cell) {
            if !push_issue(
                out,
                ValidationIssue {
                    rule_id: "SHAPESHEET_FORMULA_ERROR",
                    severity: Severity::Error,
                    page_idx,
                    shape_id: None,
                    comment_id: None,
                    message: format!("Page cell '{}' has formula error ({}).", cell_name, reason),
                    can_autofix: false,
                },
            ) {
                return;
            }
        }
    }

    // Check every shape's cells in deterministic ShapeId order.
    for shape in page.shapes.iter().take(MAX_SHAPES_PER_PAGE) {
        if out.len() >= MAX_VALIDATION_ISSUES {
            return;
        }
        for (cell_name, cell) in &shape.cells {
            if out.len() >= MAX_VALIDATION_ISSUES {
                return;
            }
            if let Some(reason) = cell_error_reason(cell) {
                if !push_issue(
                    out,
                    ValidationIssue {
                        rule_id: "SHAPESHEET_FORMULA_ERROR",
                        severity: Severity::Error,
                        page_idx,
                        shape_id: Some(shape.id),
                        comment_id: None,
                        message: format!(
                            "Shape #{} cell '{}' has formula error ({}).",
                            shape.id, cell_name, reason
                        ),
                        can_autofix: false,
                    },
                ) {
                    return;
                }
            }
        }
    }
}

// ── Review-readiness rules ───────────────────────────────────────────────────

fn check_empty_labels(
    doc: &Diagram,
    page: &Page,
    page_idx: usize,
    ordered_top: &[ShapeId],
    out: &mut Vec<ValidationIssue>,
) {
    for &sid in ordered_top {
        if out.len() >= MAX_VALIDATION_ISSUES {
            return;
        }
        let Some(s) = page.shape(sid) else {
            continue;
        };
        if !is_visible_on_page(page, s)
            || s.is_1d
            || s.kind == ShapeKind::Guide
            || matches!(s.kind, ShapeKind::Foreign { .. })
            || !matches!(s.structure.kind, StructureKind::None)
            || is_dimension_line(s)
            || is_decorative_2d(doc, s)
        {
            continue;
        }

        let resolved = resolve_shape_fields(doc, page_idx, s).plain_string();
        if !resolved.trim().is_empty() {
            continue;
        }
        if s.kind == ShapeKind::Group {
            let mut seen = BTreeSet::new();
            if group_has_any_text(doc, page, page_idx, s, 0, &mut seen) {
                continue;
            }
        }

        if !push_issue(
            out,
            ValidationIssue {
                rule_id: "SHAPE_EMPTY_LABEL",
                severity: Severity::Warning,
                page_idx,
                shape_id: Some(sid),
                comment_id: None,
                message: format!("Shape #{} ('{}') has a blank text label.", sid, s.name),
                can_autofix: false,
            },
        ) {
            return;
        }
    }
}

fn check_unresolved_comments(
    doc: &Diagram,
    page: &Page,
    page_idx: usize,
    out: &mut Vec<ValidationIssue>,
) {
    for comment in page_comments(doc, page.id) {
        if out.len() >= MAX_VALIDATION_ISSUES {
            return;
        }
        if comment.resolved {
            continue;
        }
        let preview: String = comment.text.trim().chars().take(60).collect();
        let message = if preview.is_empty() {
            format!("Unresolved review comment #{}.", comment.id)
        } else {
            format!("Unresolved review comment #{}: \"{}\"", comment.id, preview)
        };
        if !push_issue(
            out,
            ValidationIssue {
                rule_id: "COMMENT_UNRESOLVED",
                severity: Severity::Info,
                page_idx,
                shape_id: comment.shape_id,
                comment_id: Some(comment.id),
                message,
                can_autofix: false,
            },
        ) {
            return;
        }
    }
}

// ── Atomic undoable auto-fix ─────────────────────────────────────────────────

/// Builds an atomic, undoable [`DiagramOp`] transaction that clamps every
/// off-page visible shape on `doc.pages[page_idx]` cleanly inside page margins.
pub fn fix_out_of_bounds_ops(doc: &Diagram, page_idx: usize) -> Vec<DiagramOp> {
    let Some(page) = doc.pages.get(page_idx) else {
        return Vec::new();
    };
    if !page.width_in.is_finite()
        || !page.height_in.is_finite()
        || page.width_in <= 0.0
        || page.height_in <= 0.0
    {
        return Vec::new();
    }

    let margin = 0.25_f64
        .min(page.width_in * 0.1)
        .min(page.height_in * 0.1)
        .max(0.0);
    let inner_w = (page.width_in - 2.0 * margin).max(0.0);
    let inner_h = (page.height_in - 2.0 * margin).max(0.0);

    let mut ops = Vec::new();
    let mut seen: BTreeSet<ShapeId> = BTreeSet::new();

    for &sid in page.top_level.iter().take(MAX_SHAPES_PER_PAGE) {
        if !seen.insert(sid) {
            continue;
        }
        let Some(s) = page.shape(sid) else {
            continue;
        };
        if !is_visible_on_page(page, s) || s.kind == ShapeKind::Guide {
            continue;
        }
        let Some(aabb) = shape_page_aabb(page, sid) else {
            continue;
        };
        if !is_completely_out_of_page_bounds(aabb, page.width_in, page.height_in) {
            continue;
        }
        if !aabb.iter().all(|v| v.is_finite()) || !s.xform.is_finite() {
            continue;
        }

        let [x0, y0, x1, y1] = aabb;
        let shape_w = (x1 - x0).max(0.0);
        let shape_h = (y1 - y0).max(0.0);

        let dx = if shape_w <= inner_w {
            let max_x0 = (page.width_in - margin - shape_w).max(margin);
            let target_x0 = x0.clamp(margin, max_x0);
            target_x0 - x0
        } else {
            (page.width_in * 0.5) - ((x0 + x1) * 0.5)
        };

        let dy = if shape_h <= inner_h {
            let max_y0 = (page.height_in - margin - shape_h).max(margin);
            let target_y0 = y0.clamp(margin, max_y0);
            target_y0 - y0
        } else {
            (page.height_in * 0.5) - ((y0 + y1) * 0.5)
        };

        if !dx.is_finite() || !dy.is_finite() || (dx.abs() <= 1e-9 && dy.abs() <= 1e-9) {
            continue;
        }

        let mut new_xform = s.xform;
        new_xform.pin_x += dx;
        new_xform.pin_y += dy;
        ops.push(DiagramOp::SetShapeXform {
            page_id: page.id,
            shape_id: sid,
            xform: new_xform,
        });

        if s.is_1d {
            if let Some(mut line) = s.line_1d {
                if line.is_finite() {
                    line.begin_x += dx;
                    line.begin_y += dy;
                    line.end_x += dx;
                    line.end_y += dy;
                    ops.push(DiagramOp::SetShapeLine1D {
                        page_id: page.id,
                        shape_id: sid,
                        line_1d: Some(line),
                    });
                }
            }
        }
    }

    ops
}

// ── Classification & helper predicates ───────────────────────────────────────

fn is_visible_on_page(page: &Page, shape: &Shape) -> bool {
    let (visible, ..) = page.effective_layer_state(&shape.layer_members);
    visible
}

fn is_dimension_line(shape: &Shape) -> bool {
    shape.cells.contains_key(CELL_DIM_KIND)
}

fn is_container_structure(kind: &StructureKind) -> bool {
    matches!(
        kind,
        StructureKind::Container { .. } | StructureKind::Swimlane { .. } | StructureKind::List { .. }
    )
}

fn is_title_block(doc: &Diagram, shape: &Shape) -> bool {
    let master_name = shape
        .master_id
        .and_then(|mid| doc.master(mid))
        .map(|m| m.name.as_str())
        .unwrap_or("");
    for candidate in [master_name, shape.name.as_str()] {
        let lower = candidate.trim().to_ascii_lowercase();
        if lower.contains("title block")
            || lower.contains("titleblock")
            || lower.contains("title_block")
            || lower.contains("page border")
        {
            return true;
        }
    }
    if let Some(cat) = shape
        .cells
        .get("User.msvShapeCategories")
        .and_then(|c| c.val.as_str())
    {
        let lower = cat.to_ascii_lowercase();
        if lower.contains("title") || lower.contains("border") {
            return true;
        }
    }
    false
}

fn is_orphan_exempt(doc: &Diagram, shape: &Shape) -> bool {
    !matches!(shape.structure.kind, StructureKind::None)
        || matches!(shape.kind, ShapeKind::Foreign { .. })
        || is_dimension_line(shape)
        || is_title_block(doc, shape)
}

fn is_decorative_2d(doc: &Diagram, shape: &Shape) -> bool {
    if is_title_block(doc, shape) {
        return true;
    }
    // Thin dividers / rules / tiny markers are decorative.
    if shape.xform.width.abs() < 0.05 || shape.xform.height.abs() < 0.05 {
        return true;
    }
    let style = resolve_style(doc, shape, None);
    if matches!(style.fill, Fill::Picture { .. }) {
        return true;
    }
    let no_fill = matches!(style.fill, Fill::None);
    let no_stroke = style.stroke.color.is_none() || style.stroke.width_pt <= 0.0;
    if no_fill && no_stroke && shape.kind != ShapeKind::Group {
        return true;
    }
    false
}

fn is_decision_shape(doc: &Diagram, shape: &Shape) -> bool {
    let geoms = resolve_geoms(doc, shape, None);

    // 1. Preset name hint.
    for g in &geoms {
        if g.no_show || g.del {
            continue;
        }
        for row in &g.rows {
            if let GeomRow::Preset { name, .. } = row {
                let lower = name.to_ascii_lowercase();
                if lower.contains("diamond") || lower.contains("decision") {
                    return true;
                }
            }
        }
    }

    // 2. Master or shape name hint.
    let master_name = shape
        .master_id
        .and_then(|mid| doc.master(mid))
        .map(|m| m.name.as_str())
        .unwrap_or("");
    for candidate in [master_name, shape.name.as_str()] {
        let lower = candidate.trim().to_ascii_lowercase();
        if lower.contains("decision")
            || lower.contains("diamond")
            || lower.contains("gateway")
            || lower.contains("rhombus")
        {
            return true;
        }
    }

    // 3. Geometric 4-midpoint diamond check.
    is_diamond_geometry(&geoms, shape.xform.width, shape.xform.height)
}

fn is_diamond_geometry(geoms: &[GeomSection], width: f64, height: f64) -> bool {
    let Some(first) = geoms.iter().find(|g| !g.no_show && !g.del && !g.rows.is_empty()) else {
        return false;
    };
    let w = if width.is_finite() && width.abs() > 1e-6 {
        width.abs()
    } else {
        1.0
    };
    let h = if height.is_finite() && height.abs() > 1e-6 {
        height.abs()
    } else {
        1.0
    };
    let mut pts: Vec<(f64, f64)> = Vec::new();
    for row in &first.rows {
        let p = match *row {
            GeomRow::RelMoveTo { x, y } | GeomRow::RelLineTo { x, y } => Some((x, y)),
            GeomRow::MoveTo { x, y } | GeomRow::LineTo { x, y } => Some((x / w, y / h)),
            _ => return false,
        };
        if let Some((px, py)) = p {
            if !px.is_finite() || !py.is_finite() {
                return false;
            }
            pts.push((px, py));
        }
    }
    if pts.len() >= 2 {
        let first_p = pts[0];
        if let Some(&last_p) = pts.last() {
            if (first_p.0 - last_p.0).abs() < 1e-4 && (first_p.1 - last_p.1).abs() < 1e-4 {
                pts.pop();
            }
        }
    }
    if pts.len() != 4 {
        return false;
    }
    let midpoints = [(0.5, 0.0), (1.0, 0.5), (0.5, 1.0), (0.0, 0.5)];
    midpoints.iter().all(|&(mx, my)| {
        pts.iter()
            .any(|&(px, py)| (px - mx).abs() < 0.08 && (py - my).abs() < 0.08)
    })
}

fn display_shape_name(doc: &Diagram, page: &Page, page_idx: usize, shape: &Shape) -> String {
    let resolved = resolve_shape_fields(doc, page_idx, shape).plain_string();
    let trimmed = resolved.trim();
    if !trimmed.is_empty() {
        return trimmed.chars().take(48).collect();
    }
    if shape.kind == ShapeKind::Group {
        let mut seen = BTreeSet::new();
        if let Some(child_text) = first_group_text(doc, page, page_idx, shape, 0, &mut seen) {
            return child_text.chars().take(48).collect();
        }
    }
    shape.name.clone()
}

fn first_group_text(
    doc: &Diagram,
    page: &Page,
    page_idx: usize,
    group: &Shape,
    depth: usize,
    seen: &mut BTreeSet<ShapeId>,
) -> Option<String> {
    if depth >= MAX_GROUP_DEPTH {
        return None;
    }
    for &cid in &group.children {
        if !seen.insert(cid) {
            continue;
        }
        let Some(child) = page.shape(cid) else {
            continue;
        };
        let t = resolve_shape_fields(doc, page_idx, child).plain_string();
        let tr = t.trim();
        if !tr.is_empty() {
            return Some(tr.to_string());
        }
        if child.kind == ShapeKind::Group {
            if let Some(found) = first_group_text(doc, page, page_idx, child, depth + 1, seen) {
                return Some(found);
            }
        }
    }
    None
}

fn group_has_any_text(
    doc: &Diagram,
    page: &Page,
    page_idx: usize,
    group: &Shape,
    depth: usize,
    seen: &mut BTreeSet<ShapeId>,
) -> bool {
    first_group_text(doc, page, page_idx, group, depth, seen).is_some()
}

fn map_group_descendants(
    page: &Page,
    group: &Shape,
    root_id: ShapeId,
    depth: usize,
    map: &mut BTreeMap<ShapeId, ShapeId>,
) {
    if depth >= MAX_GROUP_DEPTH {
        return;
    }
    for &cid in &group.children {
        if map.contains_key(&cid) {
            continue;
        }
        map.insert(cid, root_id);
        if let Some(child) = page.shape(cid) {
            if child.kind == ShapeKind::Group {
                map_group_descendants(page, child, root_id, depth + 1, map);
            }
        }
    }
}
