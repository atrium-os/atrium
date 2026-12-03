//! In-process pure-Rust Excalidraw v2 (`.excalidraw`) JSON writer.
//!
//! Compiles unconditionally even under `--no-default-features` with ZERO
//! external JSON/XML/image parser dependencies (pure RFC 8259 JSON emitter).
//! Enforces `MAX_EXPORT_BYTES` (16 MiB) and strictly allowlists `https://`,
//! `http://`, and `mailto:` hyperlinks.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use officina_diagram::containers::{
    parse_depends_on_refs, DEPENDSON_CONTAINED_BY, DEPENDSON_LIST_MEMBER,
};
use officina_diagram::geom::{apply, shape_to_parent};
use officina_diagram::hyperlinks::is_safe_external_url;
use officina_diagram::model::*;
use officina_diagram::routing::{manual_waypoints, shape_page_affine};
use officina_diagram::shapesheet::{resolve_geoms, resolve_shape_fields, resolve_style};
use officina_diagram::units::PT_PER_IN;

use super::*;

// ── Pure-Rust RFC 8259 JSON emitter helpers ──────────────────────────────────

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn push_json_num(out: &mut String, v: f64) {
    if !v.is_finite() || v.abs() > 1e15 {
        out.push('0');
        return;
    }
    let rounded = (v * 10_000.0).round() / 10_000.0;
    if !rounded.is_finite() {
        out.push('0');
        return;
    }
    let clean = if rounded == 0.0 { 0.0 } else { rounded };
    if (clean - clean.round()).abs() < 1e-6 {
        let _ = write!(out, "{}", clean.round() as i64);
    } else {
        let s = format!("{clean:.4}");
        let trimmed = s.trim_end_matches('0').trim_end_matches('.');
        if trimmed.is_empty() || trimmed == "-0" {
            out.push('0');
        } else {
            out.push_str(trimmed);
        }
    }
}

fn push_json_opt_str(out: &mut String, v: Option<&str>) {
    match v {
        Some(s) => push_json_str(out, s),
        None => out.push_str("null"),
    }
}

fn hex_rgb(c: Rgba) -> String {
    format!("#{:06x}", (c >> 8) & 0x00FF_FFFF)
}

fn check_budget(buf: &str) -> Result<(), String> {
    if buf.len() > MAX_EXPORT_BYTES {
        return Err("Excalidraw export exceeds MAX_EXPORT_BYTES".into());
    }
    Ok(())
}

/// Deterministic non-zero seed / versionNonce derived from an element ID string.
fn stable_seed(tag: &str) -> u32 {
    let mut h: u32 = 2_166_136_261;
    for &b in tag.as_bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(16_777_619);
    }
    (h & 0x7FFF_FFFF).max(1)
}

fn resolved_shape_plain_text(doc: &Diagram, page_idx: usize, shape: &Shape) -> String {
    if !shape.text.fields.is_empty() && doc.pages.get(page_idx).is_some() {
        resolve_shape_fields(doc, page_idx, shape).plain_string()
    } else {
        shape.text.plain_string()
    }
}

fn first_safe_link(shape: &Shape) -> Option<&str> {
    shape
        .hyperlinks
        .iter()
        .map(|h| h.address.trim())
        .find(|a| is_safe_external_url(a))
}

fn font_family_id(shape: &Shape) -> u32 {
    if let Some(cs) = shape.text.char_styles.first() {
        let lower = cs.font.to_ascii_lowercase();
        if lower.contains("mono") || lower.contains("code") || lower.contains("cascadia") {
            return 3; // Cascadia (monospace)
        }
    }
    2 // Helvetica (clean sans-serif)
}

fn font_size_px(shape: &Shape) -> f64 {
    shape
        .text
        .char_styles
        .first()
        .map(|cs| cs.size_pt)
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|pt| (pt * (PX_PER_IN / PT_PER_IN)).clamp(6.0, 200.0))
        .unwrap_or(20.0)
}

fn text_color_hex(doc: &Diagram, shape: &Shape) -> String {
    shape
        .text
        .char_styles
        .first()
        .map(|cs| hex_rgb(cs.color.resolve(&doc.theme, &doc.palette)))
        .unwrap_or_else(|| "#1e1e1e".into())
}

fn text_h_align(shape: &Shape) -> &'static str {
    match shape.text.para_styles.first().map(|p| p.align) {
        Some(HAlign::Left) => "left",
        Some(HAlign::Right) => "right",
        _ => "center",
    }
}

fn text_v_align(v: Option<VAlign>) -> &'static str {
    match v {
        Some(VAlign::Top) => "top",
        Some(VAlign::Bottom) => "bottom",
        _ => "middle",
    }
}

fn stroke_style_str(dash: &DashPattern) -> &'static str {
    match dash {
        DashPattern::Solid => "solid",
        DashPattern::Dot => "dotted",
        DashPattern::Dash
        | DashPattern::DashDot
        | DashPattern::DashDotDot
        | DashPattern::LongDash
        | DashPattern::Custom(_, _) => "dashed",
    }
}

fn fill_bg_and_style(doc: &Diagram, fill: &Fill) -> (String, &'static str) {
    match fill {
        Fill::None | Fill::Picture { .. } => ("transparent".into(), "solid"),
        Fill::Solid(c) => (hex_rgb(c.resolve(&doc.theme, &doc.palette)), "solid"),
        Fill::Hatch { pattern, fg, .. } => {
            let style = match pattern {
                HatchPattern::Cross | HatchPattern::CrossDiag => "cross-hatch",
                _ => "hachure",
            };
            (hex_rgb(fg.resolve(&doc.theme, &doc.palette)), style)
        }
        Fill::Linear { stops, .. } | Fill::Radial { stops, .. } => {
            if let Some(first) = stops.first() {
                (hex_rgb(first.color.resolve(&doc.theme, &doc.palette)), "solid")
            } else {
                ("transparent".into(), "solid")
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ex2DKind {
    Frame,
    Rectangle { rounded: bool },
    Diamond,
    Ellipse,
    Freedraw,
    StandaloneText,
}

fn classify_2d_shape(
    doc: &Diagram,
    shape: &Shape,
    rounding_in: f64,
    fill_none: bool,
    stroke_none: bool,
    plain_text: &str,
) -> Ex2DKind {
    if matches!(
        shape.structure.kind,
        StructureKind::Container { .. }
            | StructureKind::Swimlane { .. }
            | StructureKind::List { .. }
    ) {
        return Ex2DKind::Frame;
    }

    if shape
        .cells
        .get(CELL_EXCALIDRAW_TYPE)
        .and_then(|c| c.val.as_str())
        .is_some_and(|t| t.eq_ignore_ascii_case("freedraw"))
    {
        return Ex2DKind::Freedraw;
    }

    let geoms = resolve_geoms(doc, shape, None);
    for sec in &geoms {
        if sec.no_show || sec.del {
            continue;
        }
        for row in &sec.rows {
            match row {
                GeomRow::Ellipse { .. } => return Ex2DKind::Ellipse,
                GeomRow::Preset { name, .. } => {
                    let lower = name.to_ascii_lowercase();
                    if lower == "ellipse" {
                        return Ex2DKind::Ellipse;
                    }
                    if lower == "diamond" || lower.contains("decision") {
                        return Ex2DKind::Diamond;
                    }
                    if lower == "roundrect" {
                        return Ex2DKind::Rectangle { rounded: true };
                    }
                }
                _ => {}
            }
        }
    }

    // Heuristic for non-preset 5-row relative diamond geometry.
    if let Some(sec) = geoms.first().filter(|s| !s.no_show && !s.del) {
        if sec.rows.len() == 5
            && matches!(sec.rows[0], GeomRow::RelMoveTo { x, y } if (x - 0.5).abs() < 0.05 && y.abs() < 0.05)
            && matches!(sec.rows[1], GeomRow::RelLineTo { x, y } if (x - 1.0).abs() < 0.05 && (y - 0.5).abs() < 0.05)
        {
            return Ex2DKind::Diamond;
        }
    }

    if fill_none && stroke_none && !plain_text.is_empty() {
        return Ex2DKind::StandaloneText;
    }

    Ex2DKind::Rectangle {
        rounded: rounding_in.is_finite() && rounding_in > 1e-4,
    }
}

fn extract_freedraw_points_px(
    doc: &Diagram,
    page: &Page,
    shape: &Shape,
    page_h_in: f64,
) -> Vec<(f64, f64)> {
    let xf = shape_page_affine(page, shape.id).unwrap_or_else(|| shape_to_parent(&shape.xform));
    let w = if shape.xform.width.is_finite() {
        shape.xform.width
    } else {
        1.0
    };
    let h = if shape.xform.height.is_finite() {
        shape.xform.height
    } else {
        1.0
    };
    let geoms = resolve_geoms(doc, shape, None);
    let mut pts_px = Vec::new();
    for sec in &geoms {
        if sec.no_show || sec.del {
            continue;
        }
        for row in &sec.rows {
            if pts_px.len() >= MAX_POINTS_PER_ELEMENT {
                break;
            }
            let local = match *row {
                GeomRow::MoveTo { x, y } | GeomRow::LineTo { x, y } => Some((x, y)),
                GeomRow::RelMoveTo { x, y } | GeomRow::RelLineTo { x, y } => Some((x * w, y * h)),
                GeomRow::RelCubBezTo { x, y, .. } | GeomRow::RelQuadBezTo { x, y, .. } => {
                    Some((x * w, y * h))
                }
                _ => None,
            };
            if let Some((lx, ly)) = local {
                let (px_in, py_in) = apply(&xf, lx, ly);
                if px_in.is_finite() && py_in.is_finite() {
                    pts_px.push((px_in * PX_PER_IN, (page_h_in - py_in) * PX_PER_IN));
                }
            }
        }
    }
    pts_px
}

fn connector_points_in(shape: &Shape) -> Vec<(f64, f64)> {
    let l1d = shape.line_1d.unwrap_or_default();
    let p_start = (
        if l1d.begin_x.is_finite() { l1d.begin_x } else { 0.0 },
        if l1d.begin_y.is_finite() { l1d.begin_y } else { 0.0 },
    );
    let p_end = (
        if l1d.end_x.is_finite() { l1d.end_x } else { 1.0 },
        if l1d.end_y.is_finite() { l1d.end_y } else { 0.0 },
    );

    let manual = manual_waypoints(shape);
    if !manual.is_empty() {
        let mut pts = Vec::with_capacity(manual.len() + 2);
        pts.push(p_start);
        for &(wx, wy) in manual.iter().take(MAX_POINTS_PER_ELEMENT.saturating_sub(2)) {
            if wx.is_finite() && wy.is_finite() {
                pts.push((wx, wy));
            }
        }
        pts.push(p_end);
        return pts;
    }

    if let Some(sec) = shape.geoms.first() {
        let xf = shape_to_parent(&shape.xform);
        let mut gpts = Vec::new();
        let mut all_linear = true;
        for row in &sec.rows {
            if gpts.len() >= MAX_POINTS_PER_ELEMENT {
                break;
            }
            match *row {
                GeomRow::MoveTo { x, y } | GeomRow::LineTo { x, y } => {
                    let p = apply(&xf, x, y);
                    if p.0.is_finite() && p.1.is_finite() {
                        gpts.push(p);
                    }
                }
                _ => {
                    all_linear = false;
                    break;
                }
            }
        }
        if all_linear && gpts.len() >= 2 {
            return gpts;
        }
    }

    vec![p_start, p_end]
}

fn polyline_midpoint(pts: &[(f64, f64)]) -> (f64, f64) {
    if pts.is_empty() {
        return (0.0, 0.0);
    }
    if pts.len() == 1 {
        return pts[0];
    }
    let mut total = 0.0;
    for w in pts.windows(2) {
        total += (w[1].0 - w[0].0).hypot(w[1].1 - w[0].1);
    }
    if total <= 1e-9 {
        return pts[0];
    }
    let target = total * 0.5;
    let mut acc = 0.0;
    for w in pts.windows(2) {
        let seg = (w[1].0 - w[0].0).hypot(w[1].1 - w[0].1);
        if acc + seg >= target && seg > 1e-9 {
            let t = ((target - acc) / seg).clamp(0.0, 1.0);
            return (w[0].0 + (w[1].0 - w[0].0) * t, w[0].1 + (w[1].1 - w[0].1) * t);
        }
        acc += seg;
    }
    pts[pts.len() / 2]
}

fn collect_group_ids(shape: &Shape, group_parent: &HashMap<ShapeId, ShapeId>) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = shape.id;
    let mut seen = HashSet::new();
    seen.insert(cur);
    let mut depth = 0usize;
    while let Some(&gid) = group_parent.get(&cur) {
        depth += 1;
        if !seen.insert(gid) || depth > MAX_GROUP_DEPTH {
            break;
        }
        out.push(format!("g{gid}"));
        cur = gid;
    }
    if let Some(raw) = shape
        .cells
        .get(CELL_EXCALIDRAW_GROUPS)
        .and_then(|c| c.val.as_str())
    {
        for tok in raw.split(',') {
            let t = tok.trim();
            if !t.is_empty() && !out.iter().any(|x| x == t) && out.len() < 16 {
                out.push(t.to_string());
            }
        }
    }
    out
}

fn push_group_ids(out: &mut String, group_ids: &[String]) {
    out.push('[');
    for (i, g) in group_ids.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push_json_str(out, g);
    }
    out.push(']');
}

fn push_bound_elements(out: &mut String, bound: &[(String, &'static str)]) {
    if bound.is_empty() {
        out.push_str("null");
        return;
    }
    out.push('[');
    for (i, (id, kind)) in bound.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"id\":");
        push_json_str(out, id);
        out.push_str(",\"type\":");
        push_json_str(out, kind);
        out.push('}');
    }
    out.push(']');
}

#[allow(clippy::too_many_arguments)]
fn emit_common_fields(
    out: &mut String,
    id: &str,
    el_type: &str,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    angle: f64,
    stroke_color: &str,
    bg_color: &str,
    fill_style: &str,
    stroke_width: f64,
    stroke_style: &str,
    opacity: u32,
    group_ids: &[String],
    frame_id: Option<&str>,
    roundness_type: Option<u8>,
    bound_elements: &[(String, &'static str)],
    link: Option<&str>,
) {
    let seed = stable_seed(id);
    out.push_str("{\"id\":");
    push_json_str(out, id);
    out.push_str(",\"type\":");
    push_json_str(out, el_type);
    out.push_str(",\"x\":");
    push_json_num(out, x);
    out.push_str(",\"y\":");
    push_json_num(out, y);
    out.push_str(",\"width\":");
    push_json_num(out, w);
    out.push_str(",\"height\":");
    push_json_num(out, h);
    out.push_str(",\"angle\":");
    push_json_num(out, angle);
    out.push_str(",\"strokeColor\":");
    push_json_str(out, stroke_color);
    out.push_str(",\"backgroundColor\":");
    push_json_str(out, bg_color);
    out.push_str(",\"fillStyle\":");
    push_json_str(out, fill_style);
    out.push_str(",\"strokeWidth\":");
    push_json_num(out, stroke_width);
    out.push_str(",\"strokeStyle\":");
    push_json_str(out, stroke_style);
    out.push_str(",\"roughness\":0,\"opacity\":");
    let _ = write!(out, "{}", opacity.min(100));
    out.push_str(",\"groupIds\":");
    push_group_ids(out, group_ids);
    out.push_str(",\"frameId\":");
    push_json_opt_str(out, frame_id);
    out.push_str(",\"roundness\":");
    match roundness_type {
        Some(rt) => {
            let _ = write!(out, "{{\"type\":{rt}}}");
        }
        None => out.push_str("null"),
    }
    let _ = write!(
        out,
        ",\"seed\":{seed},\"version\":1,\"versionNonce\":{},\"isDeleted\":false,\"boundElements\":",
        seed.wrapping_add(1)
    );
    push_bound_elements(out, bound_elements);
    out.push_str(",\"updated\":1,\"link\":");
    push_json_opt_str(out, link);
    out.push_str(",\"locked\":false");
}

#[allow(clippy::too_many_arguments)]
fn emit_text_element(
    out: &mut String,
    first: &mut bool,
    id: &str,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    angle: f64,
    text: &str,
    font_size: f64,
    font_family: u32,
    text_align: &str,
    vertical_align: &str,
    color: &str,
    opacity: u32,
    group_ids: &[String],
    frame_id: Option<&str>,
    container_id: Option<&str>,
    link: Option<&str>,
) -> Result<(), String> {
    if !*first {
        out.push_str(",\n");
    }
    *first = false;
    out.push_str("    ");
    emit_common_fields(
        out,
        id,
        "text",
        x,
        y,
        w,
        h,
        angle,
        color,
        "transparent",
        "solid",
        1.0,
        "solid",
        opacity,
        group_ids,
        frame_id,
        None,
        &[],
        link,
    );
    out.push_str(",\"text\":");
    push_json_str(out, text);
    let _ = write!(out, ",\"fontSize\":");
    push_json_num(out, font_size);
    let _ = write!(out, ",\"fontFamily\":{font_family},\"textAlign\":");
    push_json_str(out, text_align);
    out.push_str(",\"verticalAlign\":");
    push_json_str(out, vertical_align);
    out.push_str(",\"containerId\":");
    push_json_opt_str(out, container_id);
    out.push_str(",\"originalText\":");
    push_json_str(out, text);
    out.push_str(",\"lineHeight\":1.25}");
    check_budget(out)
}

fn write_page_inner(doc: &Diagram, page: &Page, page_idx: usize) -> Result<Vec<u8>, String> {
    let page_h_in = if page.height_in.is_finite() && page.height_in > 0.0 {
        page.height_in
    } else {
        8.5
    };
    let view_bg = page
        .cells
        .get(CELL_EXCALIDRAW_BG)
        .and_then(|c| c.val.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 64)
        .unwrap_or("#ffffff");

    let shape_map: HashMap<ShapeId, &Shape> = page.shapes.iter().map(|s| (s.id, s)).collect();

    // Index container/frame ownership (`frame_of`) and Visio `ShapeKind::Group` ancestry (`group_of`).
    let mut frame_of: HashMap<ShapeId, ShapeId> = HashMap::new();
    let mut group_of: HashMap<ShapeId, ShapeId> = HashMap::new();

    for sh in &page.shapes {
        if matches!(
            sh.structure.kind,
            StructureKind::Container { .. }
                | StructureKind::Swimlane { .. }
                | StructureKind::List { .. }
        ) {
            for &mid in &sh.structure.members {
                if mid != sh.id && shape_map.get(&mid).is_some_and(|m| !m.is_1d) {
                    frame_of.entry(mid).or_insert(sh.id);
                }
            }
        }
        if sh.kind == ShapeKind::Group {
            for &cid in &sh.children {
                if cid != sh.id && shape_map.contains_key(&cid) {
                    group_of.entry(cid).or_insert(sh.id);
                }
            }
        }
    }
    // Also honor `DEPENDSON(1|4, Sheet.<container>!SheetRef())` formulas on member shapes.
    for sh in &page.shapes {
        if sh.is_1d || frame_of.contains_key(&sh.id) {
            continue;
        }
        if let Some(rel) = sh.structure.relationships.as_deref() {
            for (code, target_id) in parse_depends_on_refs(rel) {
                if (code == DEPENDSON_CONTAINED_BY || code == DEPENDSON_LIST_MEMBER)
                    && target_id != sh.id
                    && shape_map.get(&target_id).is_some_and(|c| {
                        !c.is_1d
                            && matches!(
                                c.structure.kind,
                                StructureKind::Container { .. }
                                    | StructureKind::Swimlane { .. }
                                    | StructureKind::List { .. }
                            )
                    })
                {
                    frame_of.entry(sh.id).or_insert(target_id);
                    break;
                }
            }
        }
    }

    // Break any cycle in `frame_of` defensively.
    let frame_keys: Vec<ShapeId> = frame_of.keys().copied().collect();
    for sid in frame_keys {
        let mut seen = HashSet::new();
        seen.insert(sid);
        let mut cur = sid;
        let mut steps = 0usize;
        while let Some(&p) = frame_of.get(&cur) {
            steps += 1;
            if !seen.insert(p) || steps > MAX_GROUP_DEPTH {
                frame_of.remove(&sid);
                break;
            }
            cur = p;
        }
    }

    // Pre-index connects by connector ID and collect bound arrows per target 2D shape.
    let mut edge_glue: HashMap<ShapeId, (Option<ShapeId>, Option<ShapeId>)> = HashMap::new();
    let mut arrows_bound_to: HashMap<ShapeId, Vec<ShapeId>> = HashMap::new();
    for c in &page.connects {
        if !shape_map.contains_key(&c.to_sheet) {
            continue;
        }
        let entry = edge_glue.entry(c.from_sheet).or_insert((None, None));
        if c.from_part == FROM_PART_BEGIN {
            entry.0 = Some(c.to_sheet);
            let list = arrows_bound_to.entry(c.to_sheet).or_default();
            if !list.contains(&c.from_sheet) {
                list.push(c.from_sheet);
            }
        } else if c.from_part == FROM_PART_END {
            entry.1 = Some(c.to_sheet);
            let list = arrows_bound_to.entry(c.to_sheet).or_default();
            if !list.contains(&c.from_sheet) {
                list.push(c.from_sheet);
            }
        }
    }

    // Order 2D shapes so frames/ancestors come before members, skipping bare container-only `Group` wrappers.
    let mut ordered_2d: Vec<ShapeId> = Vec::with_capacity(page.shapes.len());
    let mut emitted_2d: HashSet<ShapeId> = HashSet::with_capacity(page.shapes.len());

    fn push_2d_with_frames(
        sid: ShapeId,
        frame_of: &HashMap<ShapeId, ShapeId>,
        shape_map: &HashMap<ShapeId, &Shape>,
        emitted: &mut HashSet<ShapeId>,
        out: &mut Vec<ShapeId>,
    ) {
        if emitted.contains(&sid) {
            return;
        }
        let mut stack = Vec::new();
        let mut cur = sid;
        let mut guard = HashSet::new();
        while !emitted.contains(&cur) && guard.insert(cur) && stack.len() <= MAX_GROUP_DEPTH + 1 {
            if let Some(sh) = shape_map.get(&cur) {
                if !sh.is_1d {
                    stack.push(cur);
                }
            }
            if let Some(&p) = frame_of.get(&cur) {
                cur = p;
            } else {
                break;
            }
        }
        for id in stack.into_iter().rev() {
            if emitted.insert(id) {
                out.push(id);
            }
        }
    }

    for &sid in &page.top_level {
        if shape_map.get(&sid).is_some_and(|s| !s.is_1d) {
            push_2d_with_frames(sid, &frame_of, &shape_map, &mut emitted_2d, &mut ordered_2d);
        }
    }
    for sh in &page.shapes {
        if !sh.is_1d {
            push_2d_with_frames(sh.id, &frame_of, &shape_map, &mut emitted_2d, &mut ordered_2d);
        }
    }

    let mut ordered_1d: Vec<ShapeId> = Vec::new();
    let mut emitted_1d: HashSet<ShapeId> = HashSet::new();
    for &sid in &page.top_level {
        if shape_map.get(&sid).is_some_and(|s| s.is_1d) && emitted_1d.insert(sid) {
            ordered_1d.push(sid);
        }
    }
    for sh in &page.shapes {
        if sh.is_1d && emitted_1d.insert(sh.id) {
            ordered_1d.push(sh.id);
        }
    }

    let mut out = String::with_capacity(4096);
    out.push_str("{\n  \"type\": \"excalidraw\",\n  \"version\": 2,\n  \"source\": \"atrium-diagram\",\n  \"elements\": [\n");
    let mut first_el = true;

    // Emit 2D shapes (frames first by ancestor order, then rectangles/diamonds/ellipses/freedraw/text).
    for sid in ordered_2d {
        let Some(&sh) = shape_map.get(&sid) else {
            continue;
        };
        if sh.kind == ShapeKind::Guide {
            continue;
        }
        // Skip empty Visio Group wrapper when it only groups child shapes (its children get `groupIds`).
        if sh.kind == ShapeKind::Group
            && !sh.children.is_empty()
            && sh.text.is_empty()
            && matches!(sh.structure.kind, StructureKind::None)
        {
            continue;
        }

        let resolved = resolve_style(doc, sh, None);
        let fill_none = matches!(resolved.fill, Fill::None);
        let stroke_none = resolved.stroke.color.is_none() || resolved.stroke.width_pt <= 0.0;
        let plain = resolved_shape_plain_text(doc, page_idx, sh);
        let kind = classify_2d_shape(
            doc,
            sh,
            resolved.stroke.rounding_in,
            fill_none,
            stroke_none,
            &plain,
        );

        let w_in = if sh.xform.width.is_finite() {
            sh.xform.width.max(0.01)
        } else {
            1.0
        };
        let h_in = if sh.xform.height.is_finite() {
            sh.xform.height.max(0.01)
        } else {
            1.0
        };
        let center_in = shape_page_affine(page, sh.id)
            .map(|xf| apply(&xf, w_in * 0.5, h_in * 0.5))
            .filter(|(x, y)| x.is_finite() && y.is_finite())
            .unwrap_or((sh.xform.pin_x, sh.xform.pin_y));
        let x_px = (center_in.0 - w_in * 0.5) * PX_PER_IN;
        let y_px = (page_h_in - (center_in.1 + h_in * 0.5)) * PX_PER_IN;
        let w_px = w_in * PX_PER_IN;
        let h_px = h_in * PX_PER_IN;
        let angle = if sh.xform.angle.is_finite() {
            -sh.xform.angle
        } else {
            0.0
        };

        let elem_id = format!("s{}", sh.id);
        let frame_id_str = frame_of.get(&sid).map(|fid| format!("s{fid}"));
        let group_ids = collect_group_ids(sh, &group_of);
        let opacity = if resolved.opacity.is_finite() {
            (resolved.opacity.clamp(0.0, 1.0) * 100.0).round() as u32
        } else {
            100
        };
        let safe_link = first_safe_link(sh);

        let (bg_color, fill_style) = fill_bg_and_style(doc, &resolved.fill);
        let (stroke_color, stroke_w_px) = match resolved.stroke.color {
            Some(c) if resolved.stroke.width_pt.is_finite() && resolved.stroke.width_pt > 0.0 => (
                hex_rgb(c.resolve(&doc.theme, &doc.palette)),
                (resolved.stroke.width_pt * (PX_PER_IN / PT_PER_IN)).clamp(0.5, 64.0),
            ),
            _ => ("transparent".into(), 0.0),
        };
        let stroke_style = stroke_style_str(&resolved.stroke.dash);

        if kind == Ex2DKind::StandaloneText {
            emit_text_element(
                &mut out,
                &mut first_el,
                &elem_id,
                x_px,
                y_px,
                w_px,
                h_px,
                angle,
                &plain,
                font_size_px(sh),
                font_family_id(sh),
                text_h_align(sh),
                text_v_align(Some(resolved.v_align)),
                &text_color_hex(doc, sh),
                opacity,
                &group_ids,
                frame_id_str.as_deref(),
                None,
                safe_link,
            )?;
            continue;
        }

        let mut bound: Vec<(String, &'static str)> = Vec::new();
        let emit_bound_text = matches!(
            kind,
            Ex2DKind::Rectangle { .. } | Ex2DKind::Diamond | Ex2DKind::Ellipse
        ) && !plain.is_empty();
        let txt_id = format!("{elem_id}_txt");
        if emit_bound_text {
            bound.push((txt_id.clone(), "text"));
        }
        if let Some(conn_ids) = arrows_bound_to.get(&sid) {
            for &cid in conn_ids {
                bound.push((format!("s{cid}"), "arrow"));
            }
        }

        if !first_el {
            out.push_str(",\n");
        }
        first_el = false;
        out.push_str("    ");

        match kind {
            Ex2DKind::Frame => {
                let frame_name = if !plain.trim().is_empty() {
                    plain.trim()
                } else if !sh.name.trim().is_empty() {
                    sh.name.trim()
                } else {
                    "Frame"
                };
                emit_common_fields(
                    &mut out,
                    &elem_id,
                    "frame",
                    x_px,
                    y_px,
                    w_px,
                    h_px,
                    angle,
                    &stroke_color,
                    &bg_color,
                    fill_style,
                    stroke_w_px,
                    stroke_style,
                    opacity,
                    &group_ids,
                    frame_id_str.as_deref(),
                    None,
                    &bound,
                    safe_link,
                );
                out.push_str(",\"name\":");
                push_json_str(&mut out, frame_name);
                out.push('}');
            }
            Ex2DKind::Freedraw => {
                let abs_pts = extract_freedraw_points_px(doc, page, sh, page_h_in);
                let (origin_x, origin_y) = abs_pts.first().copied().unwrap_or((x_px, y_px));
                emit_common_fields(
                    &mut out,
                    &elem_id,
                    "freedraw",
                    origin_x,
                    origin_y,
                    w_px,
                    h_px,
                    angle,
                    &stroke_color,
                    &bg_color,
                    fill_style,
                    stroke_w_px,
                    stroke_style,
                    opacity,
                    &group_ids,
                    frame_id_str.as_deref(),
                    None,
                    &bound,
                    safe_link,
                );
                out.push_str(",\"points\":[");
                if abs_pts.is_empty() {
                    out.push_str("[0,0],[");
                    push_json_num(&mut out, w_px);
                    out.push(',');
                    push_json_num(&mut out, h_px);
                    out.push(']');
                } else {
                    for (i, &(px, py)) in abs_pts.iter().enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        out.push('[');
                        push_json_num(&mut out, px - origin_x);
                        out.push(',');
                        push_json_num(&mut out, py - origin_y);
                        out.push(']');
                    }
                }
                out.push_str("],\"pressures\":[],\"simulatePressure\":true}");
            }
            Ex2DKind::Rectangle { rounded } => {
                emit_common_fields(
                    &mut out,
                    &elem_id,
                    "rectangle",
                    x_px,
                    y_px,
                    w_px,
                    h_px,
                    angle,
                    &stroke_color,
                    &bg_color,
                    fill_style,
                    stroke_w_px,
                    stroke_style,
                    opacity,
                    &group_ids,
                    frame_id_str.as_deref(),
                    rounded.then_some(3),
                    &bound,
                    safe_link,
                );
                out.push('}');
            }
            Ex2DKind::Diamond => {
                emit_common_fields(
                    &mut out,
                    &elem_id,
                    "diamond",
                    x_px,
                    y_px,
                    w_px,
                    h_px,
                    angle,
                    &stroke_color,
                    &bg_color,
                    fill_style,
                    stroke_w_px,
                    stroke_style,
                    opacity,
                    &group_ids,
                    frame_id_str.as_deref(),
                    None,
                    &bound,
                    safe_link,
                );
                out.push('}');
            }
            Ex2DKind::Ellipse => {
                emit_common_fields(
                    &mut out,
                    &elem_id,
                    "ellipse",
                    x_px,
                    y_px,
                    w_px,
                    h_px,
                    angle,
                    &stroke_color,
                    &bg_color,
                    fill_style,
                    stroke_w_px,
                    stroke_style,
                    opacity,
                    &group_ids,
                    frame_id_str.as_deref(),
                    None,
                    &bound,
                    safe_link,
                );
                out.push('}');
            }
            Ex2DKind::StandaloneText => {}
        }
        check_budget(&out)?;

        if emit_bound_text {
            let pad_x = (w_px * 0.08).min(12.0);
            let pad_y = (h_px * 0.1).min(10.0);
            emit_text_element(
                &mut out,
                &mut first_el,
                &txt_id,
                x_px + pad_x,
                y_px + pad_y,
                (w_px - 2.0 * pad_x).max(8.0),
                (h_px - 2.0 * pad_y).max(8.0),
                angle,
                &plain,
                font_size_px(sh),
                font_family_id(sh),
                text_h_align(sh),
                text_v_align(Some(resolved.v_align)),
                &text_color_hex(doc, sh),
                opacity,
                &group_ids,
                frame_id_str.as_deref(),
                Some(&elem_id),
                None,
            )?;
        }
    }

    // Emit 1D connectors (`arrow` / `line`) with bindings, arrowheads, dashes, and midpoint label.
    for sid in ordered_1d {
        let Some(&sh) = shape_map.get(&sid) else {
            continue;
        };
        let resolved = resolve_style(doc, sh, None);
        let l1d = sh.line_1d.unwrap_or_default();
        let (src_opt, dst_opt) = edge_glue.get(&sid).copied().unwrap_or((None, None));
        let start_ah = visio_arrow_to_excalidraw(resolved.stroke.begin_arrow);
        let end_ah = visio_arrow_to_excalidraw(resolved.stroke.end_arrow);
        let is_arrow = start_ah.is_some()
            || end_ah.is_some()
            || src_opt.is_some()
            || dst_opt.is_some();
        let el_type = if is_arrow { "arrow" } else { "line" };

        let pts_in = connector_points_in(sh);
        let pts_px: Vec<(f64, f64)> = pts_in
            .iter()
            .map(|&(x, y)| (x * PX_PER_IN, (page_h_in - y) * PX_PER_IN))
            .collect();
        let (origin_x, origin_y) = pts_px.first().copied().unwrap_or((0.0, 0.0));
        let mut min_dx = 0.0f64;
        let mut max_dx = 0.0f64;
        let mut min_dy = 0.0f64;
        let mut max_dy = 0.0f64;
        for &(px, py) in &pts_px {
            let dx = px - origin_x;
            let dy = py - origin_y;
            min_dx = min_dx.min(dx);
            max_dx = max_dx.max(dx);
            min_dy = min_dy.min(dy);
            max_dy = max_dy.max(dy);
        }
        let span_w = (max_dx - min_dx).abs();
        let span_h = (max_dy - min_dy).abs();

        let (stroke_color, stroke_w_px) = match resolved.stroke.color {
            Some(c) if resolved.stroke.width_pt.is_finite() && resolved.stroke.width_pt > 0.0 => (
                hex_rgb(c.resolve(&doc.theme, &doc.palette)),
                (resolved.stroke.width_pt * (PX_PER_IN / PT_PER_IN)).clamp(0.5, 64.0),
            ),
            _ => ("#1e1e1e".into(), 1.5),
        };
        let stroke_style = stroke_style_str(&resolved.stroke.dash);
        let opacity = if resolved.opacity.is_finite() {
            (resolved.opacity.clamp(0.0, 1.0) * 100.0).round() as u32
        } else {
            100
        };
        let eff_ext = if l1d.route_ext == 0 {
            page.routing.route_ext
        } else {
            l1d.route_ext
        };
        let roundness = (eff_ext == 2).then_some(2u8);

        let elem_id = format!("s{}", sh.id);
        let group_ids = collect_group_ids(sh, &group_of);
        let plain = resolved_shape_plain_text(doc, page_idx, sh);
        let txt_id = format!("{elem_id}_txt");
        let bound: Vec<(String, &'static str)> = if !plain.is_empty() {
            vec![(txt_id.clone(), "text")]
        } else {
            Vec::new()
        };
        let safe_link = first_safe_link(sh);

        if !first_el {
            out.push_str(",\n");
        }
        first_el = false;
        out.push_str("    ");
        emit_common_fields(
            &mut out,
            &elem_id,
            el_type,
            origin_x,
            origin_y,
            span_w,
            span_h,
            0.0,
            &stroke_color,
            "transparent",
            "solid",
            stroke_w_px,
            stroke_style,
            opacity,
            &group_ids,
            None,
            roundness,
            &bound,
            safe_link,
        );
        out.push_str(",\"points\":[");
        for (i, &(px, py)) in pts_px.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push('[');
            push_json_num(&mut out, px - origin_x);
            out.push(',');
            push_json_num(&mut out, py - origin_y);
            out.push(']');
        }
        out.push_str("],\"lastCommittedPoint\":null,\"startBinding\":");
        if let Some(src) = src_opt {
            let sid_str = format!("s{src}");
            out.push_str("{\"elementId\":");
            push_json_str(&mut out, &sid_str);
            out.push_str(",\"focus\":0,\"gap\":1}");
        } else {
            out.push_str("null");
        }
        out.push_str(",\"endBinding\":");
        if let Some(dst) = dst_opt {
            let did_str = format!("s{dst}");
            out.push_str("{\"elementId\":");
            push_json_str(&mut out, &did_str);
            out.push_str(",\"focus\":0,\"gap\":1}");
        } else {
            out.push_str("null");
        }
        out.push_str(",\"startArrowhead\":");
        push_json_opt_str(&mut out, start_ah);
        out.push_str(",\"endArrowhead\":");
        push_json_opt_str(&mut out, end_ah);
        out.push('}');
        check_budget(&out)?;

        if !plain.is_empty() {
            let (mx, my) = polyline_midpoint(&pts_px);
            let fs = font_size_px(sh);
            let lines = plain.lines().count().max(1) as f64;
            let max_chars = plain
                .lines()
                .map(|l| l.chars().count())
                .max()
                .unwrap_or(1) as f64;
            let lw = (max_chars * fs * 0.6 + 12.0).clamp(24.0, 480.0);
            let lh = (lines * fs * 1.25 + 6.0).clamp(18.0, 240.0);
            emit_text_element(
                &mut out,
                &mut first_el,
                &txt_id,
                mx - lw * 0.5,
                my - lh * 0.5,
                lw,
                lh,
                0.0,
                &plain,
                fs,
                font_family_id(sh),
                text_h_align(sh),
                "middle",
                &text_color_hex(doc, sh),
                opacity,
                &group_ids,
                None,
                Some(&elem_id),
                None,
            )?;
        }
    }

    out.push_str("\n  ],\n  \"appState\": {\n    \"viewBackgroundColor\": ");
    push_json_str(&mut out, view_bg);
    out.push_str("\n  },\n  \"files\": {}\n}\n");
    check_budget(&out)?;
    Ok(out.into_bytes())
}

/// Serializes page `page_idx` of `doc` into valid Excalidraw v2 JSON bytes.
pub fn write_page(doc: &Diagram, page_idx: usize) -> Result<Vec<u8>, String> {
    let Some(page) = doc.pages.get(page_idx) else {
        return Err(format!("page index {page_idx} out of bounds"));
    };
    write_page_inner(doc, page, page_idx)
}

/// Serializes the first foreground page (or page 0 / blank page) of `doc`
/// into valid Excalidraw v2 JSON bytes.
pub fn write(doc: &Diagram) -> Result<Vec<u8>, String> {
    if doc.pages.is_empty() {
        let blank = Page::new(1, "Page-1");
        return write_page_inner(doc, &blank, 0);
    }
    let idx = doc
        .pages
        .iter()
        .position(|p| !p.is_background)
        .unwrap_or(0);
    write_page(doc, idx)
}
