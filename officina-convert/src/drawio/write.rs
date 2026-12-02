//! In-process `.drawio` (`mxfile`) writer.
//!
//! Runs in-process over a validated [`officina_diagram::model::Diagram`] using
//! `crate::xml::esc` with **zero** XML or image parser dependencies (compiles
//! cleanly with `--no-default-features`). Emits standard uncompressed
//! `<mxfile host="Atrium Officina Diagram">...</mxfile>` XML that opens directly
//! in draw.io / diagrams.net without repair prompts.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::{self, Write};

use officina_diagram::containers::{parse_depends_on_refs, DEPENDSON_CONTAINED_BY, DEPENDSON_LIST_MEMBER};
use officina_diagram::geom::{apply, shape_to_parent};
use officina_diagram::model::*;
use officina_diagram::routing::{manual_waypoints, shape_page_affine};
use officina_diagram::shapesheet::{resolve_geoms, resolve_shape_fields, resolve_style};
use officina_diagram::units::PT_PER_IN;

use super::*;
use crate::xml::esc;

const XML_HEAD: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n";

fn fmt_num(v: f64) -> String {
    if !v.is_finite() {
        return "0".to_string();
    }
    let r = (v * 100.0).round() / 100.0;
    let r = if r == 0.0 { 0.0 } else { r };
    if (r - r.round()).abs() < 1e-6 {
        format!("{}", r.round() as i64)
    } else {
        let s = format!("{r:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

fn hex_rgb(c: Rgba) -> String {
    format!("#{:06x}", (c >> 8) & 0x00FF_FFFF)
}

fn alpha_pct(c: Rgba) -> u32 {
    (((c & 0xFF) as f64 / 255.0) * 100.0).round().clamp(0.0, 100.0) as u32
}

/// Escapes plain text for draw.io `html=1` labels (`\n` -> `<br>`), ready to be
/// passed through `xml::esc` for XML attribute emission.
fn encode_html_label(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\n' => out.push_str("<br>"),
            '\r' => {}
            c if (c as u32) < 0x20 && c != '\t' => {}
            c => out.push(c),
        }
    }
    out
}

/// Sanitizes a Shape Data property name into a valid, non-reserved XML attribute name
/// for `<UserObject>`.
fn sanitize_xml_attr(raw: &str, used: &mut HashSet<String>) -> String {
    let mut name = String::with_capacity(raw.len().min(64));
    for (i, c) in raw.chars().take(64).enumerate() {
        let ok = if i == 0 {
            c.is_ascii_alphabetic() || c == '_'
        } else {
            c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')
        };
        if ok {
            name.push(c);
        } else if i == 0 {
            name.push('_');
            if c.is_ascii_alphanumeric() {
                name.push(c);
            }
        } else {
            name.push('_');
        }
    }
    if name.is_empty()
        || matches!(
            name.to_ascii_lowercase().as_str(),
            "id" | "label" | "link" | "placeholders" | "xmlns"
        )
        || name.to_ascii_lowercase().starts_with("xml")
    {
        name = format!("prop_{name}");
    }
    let base = name.clone();
    let mut suffix = 2usize;
    while !used.insert(name.clone()) {
        name = format!("{base}_{suffix}");
        suffix += 1;
    }
    name
}

/// Sanitizes a font family name for semicolon-delimited draw.io `style` values.
fn sanitize_style_val(raw: &str) -> String {
    raw.chars()
        .filter(|c| !matches!(c, ';' | '=' | '"' | '<' | '>' | '\r' | '\n'))
        .take(128)
        .collect()
}

fn gradient_dir_name(angle_deg: f64) -> &'static str {
    let norm = angle_deg.rem_euclid(360.0);
    if (45.0..135.0).contains(&norm) {
        "north"
    } else if (135.0..225.0).contains(&norm) {
        "west"
    } else if (225.0..315.0).contains(&norm) {
        "south"
    } else {
        "east"
    }
}

fn push_dash_style(out: &mut String, dash: &DashPattern) {
    match dash {
        DashPattern::Solid => {}
        DashPattern::Dash => out.push_str("dashed=1;"),
        DashPattern::Dot => out.push_str("dashed=1;dashPattern=1 4;"),
        DashPattern::DashDot => out.push_str("dashed=1;dashPattern=8 4 1 4;"),
        DashPattern::DashDotDot => out.push_str("dashed=1;dashPattern=8 4 1 4 1 4;"),
        DashPattern::LongDash => out.push_str("dashed=1;dashPattern=12 6;"),
        DashPattern::Custom(vals, _) => {
            out.push_str("dashed=1;");
            let toks: Vec<String> = vals
                .iter()
                .take(16)
                .filter(|v| v.is_finite() && **v > 0.0)
                .map(|pt| fmt_num(pt * (PX_PER_IN / PT_PER_IN)))
                .collect();
            if !toks.is_empty() {
                let _ = write!(out, "dashPattern={};", toks.join(" "));
            }
        }
    }
}

fn push_text_style(
    out: &mut String,
    doc: &Diagram,
    shape: &Shape,
    v_align: Option<VAlign>,
    text_bkgnd: Option<Color>,
    wrap: bool,
) {
    out.push_str("html=1;");
    if wrap {
        out.push_str("whiteSpace=wrap;");
    }
    if let Some(cs) = shape.text.char_styles.first() {
        let fam = sanitize_style_val(&cs.font);
        if !fam.is_empty() {
            let _ = write!(out, "fontFamily={fam};");
        }
        if cs.size_pt.is_finite() && cs.size_pt > 0.0 {
            let fs_px = cs.size_pt * (PX_PER_IN / PT_PER_IN);
            let _ = write!(out, "fontSize={};", fmt_num(fs_px));
        }
        let col = cs.color.resolve(&doc.theme, &doc.palette);
        let _ = write!(out, "fontColor={};", hex_rgb(col));
        let mut bits = 0u32;
        if cs.bold {
            bits |= 1;
        }
        if cs.italic {
            bits |= 2;
        }
        if cs.underline {
            bits |= 4;
        }
        if cs.strike {
            bits |= 8;
        }
        if bits != 0 {
            let _ = write!(out, "fontStyle={bits};");
        }
    }
    if let Some(ps) = shape.text.para_styles.first() {
        let al = match ps.align {
            HAlign::Left => "left",
            HAlign::Right => "right",
            HAlign::Center | HAlign::Justify => "center",
        };
        let _ = write!(out, "align={al};");
    }
    if let Some(va) = v_align {
        let vs = match va {
            VAlign::Top => "top",
            VAlign::Middle => "middle",
            VAlign::Bottom => "bottom",
        };
        let _ = write!(out, "verticalAlign={vs};");
    }
    if let Some(tb) = text_bkgnd {
        let col = tb.resolve(&doc.theme, &doc.palette);
        let _ = write!(out, "labelBackgroundColor={};", hex_rgb(col));
    }
}

fn classify_vertex_style_prefix(
    doc: &Diagram,
    shape: &Shape,
    rounding_in: f64,
    fill_none: bool,
    stroke_none: bool,
) -> String {
    match &shape.structure.kind {
        StructureKind::Container { .. } | StructureKind::List { .. } => {
            let start_sz = shape
                .cells
                .get(CELL_DRAWIO_SWIMLANE)
                .and_then(|c| c.val.as_f64())
                .unwrap_or(23.0)
                .clamp(0.0, 2000.0);
            return format!("swimlane;startSize={};", fmt_num(start_sz));
        }
        StructureKind::Swimlane { horizontal, header_in } => {
            let start_sz = (header_in * PX_PER_IN).clamp(16.0, 400.0);
            let horiz = if *horizontal { "" } else { "horizontal=0;" };
            return format!("swimlane;{horiz}startSize={};", fmt_num(start_sz));
        }
        StructureKind::None | StructureKind::Callout { .. } => {}
    }

    if let Some(hint) = shape
        .cells
        .get(CELL_DRAWIO_SHAPE)
        .and_then(|c| c.val.as_str())
    {
        if hint.eq_ignore_ascii_case("actor") {
            return "shape=umlActor;".to_string();
        }
    }

    let geoms = resolve_geoms(doc, shape, None);
    for sec in &geoms {
        if sec.no_show || sec.del {
            continue;
        }
        for row in &sec.rows {
            match row {
                GeomRow::Ellipse { .. } => return "ellipse;".to_string(),
                GeomRow::Preset { name, adj } => {
                    let lower = name.to_ascii_lowercase();
                    if lower == "roundrect" {
                        let arc = adj
                            .iter()
                            .find(|(k, _)| k == "adj")
                            .map(|(_, v)| (*v as f64 / 1000.0).clamp(0.0, 50.0));
                        if let Some(a) = arc {
                            return format!("rounded=1;arcSize={};", fmt_num(a));
                        }
                        return "rounded=1;".to_string();
                    }
                    if lower == "ellipse" {
                        return "ellipse;".to_string();
                    }
                    if lower == "diamond" || lower.contains("decision") {
                        return "rhombus;".to_string();
                    }
                    if lower == "can" || lower.contains("magneticdisk") {
                        return "shape=cylinder3;".to_string();
                    }
                    if lower == "hexagon" || lower.contains("preparation") {
                        return "shape=hexagon;".to_string();
                    }
                    if lower == "triangle" {
                        return "triangle;".to_string();
                    }
                    if lower == "cloud" {
                        return "shape=cloud;".to_string();
                    }
                    if lower == "parallelogram" || lower.contains("inputoutput") {
                        return "shape=parallelogram;".to_string();
                    }
                    if lower == "trapezoid" {
                        return "shape=trapezoid;".to_string();
                    }
                }
                _ => {}
            }
        }
    }

    // Heuristic for non-preset diamond/hexagon/rounded shapes.
    if let Some(sec) = geoms.first().filter(|s| !s.no_show && !s.del) {
        if sec.rows.len() == 5
            && matches!(sec.rows[0], GeomRow::RelMoveTo { x, y } if (x - 0.5).abs() < 0.05 && y.abs() < 0.05)
            && matches!(sec.rows[1], GeomRow::RelLineTo { x, y } if (x - 1.0).abs() < 0.05 && (y - 0.5).abs() < 0.05)
        {
            return "rhombus;".to_string();
        }
        if sec.rows.len() == 7
            && matches!(sec.rows[0], GeomRow::RelMoveTo { x, y } if x > 0.05 && x < 0.35 && y.abs() < 0.05)
            && matches!(sec.rows[2], GeomRow::RelLineTo { x, y } if (x - 1.0).abs() < 0.05 && (y - 0.5).abs() < 0.05)
        {
            return "shape=hexagon;".to_string();
        }
    }

    if rounding_in.is_finite() && rounding_in > 1e-4 {
        return "rounded=1;".to_string();
    }
    if fill_none && stroke_none && !shape.text.is_empty() {
        return "text;".to_string();
    }
    "rounded=0;".to_string()
}

fn build_vertex_style(doc: &Diagram, shape: &Shape) -> String {
    let resolved = resolve_style(doc, shape, None);
    let fill_none = matches!(resolved.fill, Fill::None);
    let stroke_none = resolved.stroke.color.is_none() || resolved.stroke.width_pt <= 0.0;

    let mut s = classify_vertex_style_prefix(
        doc,
        shape,
        resolved.stroke.rounding_in,
        fill_none,
        stroke_none,
    );

    // Fill
    match &resolved.fill {
        Fill::None | Fill::Picture { .. } => s.push_str("fillColor=none;"),
        Fill::Solid(c) => {
            let rgba = c.resolve(&doc.theme, &doc.palette);
            let _ = write!(s, "fillColor={};", hex_rgb(rgba));
            let ap = alpha_pct(rgba);
            if ap < 100 {
                let _ = write!(s, "fillOpacity={ap};");
            }
        }
        Fill::Linear { stops, angle_deg } => {
            if let Some(first) = stops.first() {
                let c0 = first.color.resolve(&doc.theme, &doc.palette);
                let _ = write!(s, "fillColor={};", hex_rgb(c0));
                if let Some(last) = stops.last().filter(|_| stops.len() > 1) {
                    let c1 = last.color.resolve(&doc.theme, &doc.palette);
                    let _ = write!(
                        s,
                        "gradientColor={};gradientDirection={};",
                        hex_rgb(c1),
                        gradient_dir_name(*angle_deg)
                    );
                }
            } else {
                s.push_str("fillColor=none;");
            }
        }
        Fill::Radial { stops, .. } => {
            if let Some(first) = stops.first() {
                let c0 = first.color.resolve(&doc.theme, &doc.palette);
                let _ = write!(s, "fillColor={};", hex_rgb(c0));
                if let Some(last) = stops.last().filter(|_| stops.len() > 1) {
                    let c1 = last.color.resolve(&doc.theme, &doc.palette);
                    let _ = write!(s, "gradientColor={};gradientDirection=radial;", hex_rgb(c1));
                }
            } else {
                s.push_str("fillColor=none;");
            }
        }
        Fill::Hatch { fg, .. } => {
            let rgba = fg.resolve(&doc.theme, &doc.palette);
            let _ = write!(s, "fillColor={};", hex_rgb(rgba));
        }
    }

    // Stroke
    if let Some(sc) = resolved.stroke.color {
        if resolved.stroke.width_pt > 0.0 && resolved.stroke.width_pt.is_finite() {
            let rgba = sc.resolve(&doc.theme, &doc.palette);
            let sw_px = resolved.stroke.width_pt * (PX_PER_IN / PT_PER_IN);
            let _ = write!(s, "strokeColor={};strokeWidth={};", hex_rgb(rgba), fmt_num(sw_px));
        } else {
            s.push_str("strokeColor=none;");
        }
    } else {
        s.push_str("strokeColor=none;");
    }
    push_dash_style(&mut s, &resolved.stroke.dash);

    // Opacity, rotation, flips, shadow
    if resolved.opacity.is_finite() && resolved.opacity < 0.999 {
        let op = (resolved.opacity.clamp(0.0, 1.0) * 100.0).round() as u32;
        let _ = write!(s, "opacity={op};");
    }
    if shape.xform.angle.is_finite() && shape.xform.angle.abs() > 1e-6 {
        let deg = (-shape.xform.angle.to_degrees()).rem_euclid(360.0);
        if deg.abs() > 1e-4 && (360.0 - deg).abs() > 1e-4 {
            let _ = write!(s, "rotation={};", fmt_num(deg));
        }
    }
    if shape.xform.flip_x {
        s.push_str("flipH=1;");
    }
    if shape.xform.flip_y {
        s.push_str("flipV=1;");
    }
    if resolved.shadow.is_some() {
        s.push_str("shadow=1;");
    }

    push_text_style(&mut s, doc, shape, Some(resolved.v_align), resolved.text_bkgnd, true);
    s
}

fn build_edge_style(doc: &Diagram, page: &Page, shape: &Shape) -> String {
    let resolved = resolve_style(doc, shape, None);
    let l1d = shape.line_1d.unwrap_or_default();
    let eff_route = if l1d.route_style == 0 {
        page.routing.route_style
    } else {
        l1d.route_style
    };
    let eff_ext = if l1d.route_ext == 0 {
        page.routing.route_ext
    } else {
        l1d.route_ext
    };

    let mut s = String::new();
    match eff_route {
        2 | 16 => s.push_str("edgeStyle=none;"),
        _ => s.push_str("edgeStyle=orthogonalEdgeStyle;"),
    }
    if eff_ext == 2 {
        s.push_str("curved=1;");
    }
    s.push_str("rounded=0;orthogonalLoop=1;jettySize=auto;");

    // Stroke
    if let Some(sc) = resolved.stroke.color {
        let rgba = sc.resolve(&doc.theme, &doc.palette);
        let sw_px = resolved.stroke.width_pt.max(0.0) * (PX_PER_IN / PT_PER_IN);
        let _ = write!(s, "strokeColor={};strokeWidth={};", hex_rgb(rgba), fmt_num(sw_px));
    } else {
        s.push_str("strokeColor=none;");
    }
    push_dash_style(&mut s, &resolved.stroke.dash);

    // Arrowheads
    let (sa_name, sa_fill) = visio_arrow_to_drawio(resolved.stroke.begin_arrow);
    let (ea_name, ea_fill) = visio_arrow_to_drawio(resolved.stroke.end_arrow);
    let _ = write!(
        s,
        "startArrow={sa_name};startFill={};endArrow={ea_name};endFill={};",
        if sa_fill { 1 } else { 0 },
        if ea_fill { 1 } else { 0 },
    );
    if resolved.stroke.begin_arrow != 0 && resolved.stroke.begin_arrow_size != 2 {
        let _ = write!(s, "startSize={};", visio_arrow_size_to_px(resolved.stroke.begin_arrow_size));
    }
    if resolved.stroke.end_arrow != 0 && resolved.stroke.end_arrow_size != 2 {
        let _ = write!(s, "endSize={};", visio_arrow_size_to_px(resolved.stroke.end_arrow_size));
    }

    if resolved.opacity.is_finite() && resolved.opacity < 0.999 {
        let op = (resolved.opacity.clamp(0.0, 1.0) * 100.0).round() as u32;
        let _ = write!(s, "opacity={op};");
    }
    if resolved.shadow.is_some() {
        s.push_str("shadow=1;");
    }

    push_text_style(&mut s, doc, shape, None, resolved.text_bkgnd, false);
    s
}

fn build_edge_label_style(doc: &Diagram, shape: &Shape) -> String {
    let resolved = resolve_style(doc, shape, None);
    let mut s = String::from("edgeLabel;resizable=0;points=[];");
    let bg = resolved
        .text_bkgnd
        .unwrap_or_else(|| Color::rgb(0xFF, 0xFF, 0xFF));
    push_text_style(&mut s, doc, shape, Some(VAlign::Middle), Some(bg), false);
    s
}

/// Extracts interior connector waypoints in bottom-left page inches, preferring explicit
/// `manual_waypoints` and falling back to multi-segment connector geometry vertices.
fn connector_interior_waypoints(shape: &Shape) -> Vec<(f64, f64)> {
    let manual = manual_waypoints(shape);
    if !manual.is_empty() {
        return manual;
    }
    let Some(sec) = shape.geoms.first() else {
        return Vec::new();
    };
    let xf = shape_to_parent(&shape.xform);
    let mut pts = Vec::new();
    for row in &sec.rows {
        match *row {
            GeomRow::MoveTo { x, y } | GeomRow::LineTo { x, y } => {
                let p = apply(&xf, x, y);
                if p.0.is_finite() && p.1.is_finite() {
                    pts.push(p);
                }
            }
            _ => return Vec::new(),
        }
    }
    if pts.len() >= 3 {
        pts[1..pts.len() - 1].to_vec()
    } else {
        Vec::new()
    }
}

/// Resolves live `<fld>` fields (such as `PageNumber`, `PageName`, `Prop.*`, and
/// `DIMFORMAT(...)` architectural dimension readouts) into plain text for draw.io labels.
fn resolved_shape_plain_text(doc: &Diagram, page_idx: usize, shape: &Shape) -> String {
    if !shape.text.fields.is_empty() && doc.pages.get(page_idx).is_some() {
        resolve_shape_fields(doc, page_idx, shape).plain_string()
    } else {
        shape.text.plain_string()
    }
}

fn first_nonempty_link(shape: &Shape) -> Option<&str> {
    shape
        .hyperlinks
        .iter()
        .map(|h| h.address.trim())
        .find(|a| !a.is_empty())
}

fn emit_object_open(
    buf: &mut String,
    cell_id: &str,
    html_label: &str,
    shape: &Shape,
) {
    let _ = write!(buf, "<UserObject id=\"{}\" label=\"{}\"", esc(cell_id), esc(html_label));
    if let Some(addr) = first_nonempty_link(shape) {
        let _ = write!(buf, " link=\"{}\"", esc(addr));
    }
    let mut used = HashSet::new();
    for prop in &shape.properties {
        let attr_name = sanitize_xml_attr(&prop.name, &mut used);
        let _ = write!(buf, " {attr_name}=\"{}\"", esc(&prop.value));
    }
    buf.push('>');
}

fn emit_graph_model(doc: &Diagram, page: &Page, page_idx: usize, buf: &mut String) {
    let page_w_in = if page.width_in.is_finite() && page.width_in > 0.0 {
        page.width_in
    } else {
        11.0
    };
    let page_h_in = if page.height_in.is_finite() && page.height_in > 0.0 {
        page.height_in
    } else {
        8.5
    };
    let page_w_px = page_w_in * PX_PER_IN;
    let page_h_px = page_h_in * PX_PER_IN;
    let grid_px = if page.grid_spacing_in.is_finite() && page.grid_spacing_in > 0.0 {
        (page.grid_spacing_in * PX_PER_IN).clamp(1.0, 200.0)
    } else {
        10.0
    };
    let bg = page
        .cells
        .get(CELL_DRAWIO_BG)
        .and_then(|c| c.val.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("#ffffff");

    let _ = write!(
        buf,
        "<mxGraphModel dx=\"1000\" dy=\"600\" grid=\"1\" gridSize=\"{}\" guides=\"1\" tooltips=\"1\" connect=\"1\" arrows=\"1\" fold=\"1\" page=\"1\" pageScale=\"1\" pageWidth=\"{}\" pageHeight=\"{}\" background=\"{}\">\n",
        fmt_num(grid_px),
        fmt_num(page_w_px),
        fmt_num(page_h_px),
        esc(bg)
    );
    buf.push_str("      <root>\n");
    buf.push_str("        <mxCell id=\"0\"/>\n");

    // Emit layers (parent="0").
    let mut layer_cell_id: HashMap<LayerId, String> = HashMap::new();
    let default_layer_id: String;
    if page.layers.is_empty() {
        buf.push_str("        <mxCell id=\"1\" parent=\"0\"/>\n");
        default_layer_id = "1".to_string();
    } else {
        for (i, layer) in page.layers.iter().enumerate() {
            let cid = if i == 0 {
                "1".to_string()
            } else {
                format!("L{}", layer.id)
            };
            layer_cell_id.insert(layer.id, cid.clone());
            let _ = write!(buf, "        <mxCell id=\"{}\"", esc(&cid));
            if !layer.name.is_empty() {
                let _ = write!(buf, " value=\"{}\"", esc(&layer.name));
            }
            if layer.lock {
                buf.push_str(" style=\"locked=1;\"");
            }
            if !layer.visible {
                buf.push_str(" visible=\"0\"");
            }
            buf.push_str(" parent=\"0\"/>\n");
        }
        default_layer_id = "1".to_string();
    }

    // Index 2D shapes, parent ownership (containers & groups), and connects in O(N).
    let shape_map: HashMap<ShapeId, &Shape> = page.shapes.iter().map(|s| (s.id, s)).collect();
    let mut parent_of: HashMap<ShapeId, ShapeId> = HashMap::new();

    // Container / Swimlane / List membership.
    for sh in &page.shapes {
        if matches!(
            sh.structure.kind,
            StructureKind::Container { .. }
                | StructureKind::Swimlane { .. }
                | StructureKind::List { .. }
        ) {
            for &mid in &sh.structure.members {
                if mid != sh.id && shape_map.get(&mid).is_some_and(|m| !m.is_1d) {
                    parent_of.entry(mid).or_insert(sh.id);
                }
            }
        }
        if sh.kind == ShapeKind::Group {
            for &cid in &sh.children {
                if cid != sh.id && shape_map.contains_key(&cid) {
                    parent_of.entry(cid).or_insert(sh.id);
                }
            }
        }
    }
    // Also honor Visio `DEPENDSON(1|4, Sheet.<container>!SheetRef())` on member shapes.
    for sh in &page.shapes {
        if sh.is_1d || parent_of.contains_key(&sh.id) {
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
                    parent_of.entry(sh.id).or_insert(target_id);
                    break;
                }
            }
        }
    }

    // Break any cycle in `parent_of` defensively.
    let all_child_keys: Vec<ShapeId> = parent_of.keys().copied().collect();
    for sid in all_child_keys {
        let mut seen = HashSet::new();
        seen.insert(sid);
        let mut cur = sid;
        let mut steps = 0usize;
        while let Some(&p) = parent_of.get(&cur) {
            steps += 1;
            if !seen.insert(p) || steps > MAX_GROUP_DEPTH {
                parent_of.remove(&sid);
                break;
            }
            cur = p;
        }
    }

    // Compute unrotated page-space top-left `(x_px, y_px, w_px, h_px)` for each 2D shape.
    let mut page_rect_px: HashMap<ShapeId, (f64, f64, f64, f64)> = HashMap::with_capacity(page.shapes.len());
    for sh in &page.shapes {
        if sh.is_1d {
            continue;
        }
        let w_in = if sh.xform.width.is_finite() { sh.xform.width.max(0.0) } else { 0.0 };
        let h_in = if sh.xform.height.is_finite() { sh.xform.height.max(0.0) } else { 0.0 };
        let center_in = shape_page_affine(page, sh.id)
            .map(|xf| apply(&xf, w_in * 0.5, h_in * 0.5))
            .filter(|(x, y)| x.is_finite() && y.is_finite())
            .unwrap_or((sh.xform.pin_x, sh.xform.pin_y));
        let x_px = (center_in.0 - w_in * 0.5) * PX_PER_IN;
        let y_px = (page_h_in - (center_in.1 + h_in * 0.5)) * PX_PER_IN;
        page_rect_px.insert(sh.id, (x_px, y_px, w_in * PX_PER_IN, h_in * PX_PER_IN));
    }

    // Pre-index connects by connector ShapeId.
    let mut edge_glue: HashMap<ShapeId, (Option<ShapeId>, Option<ShapeId>)> = HashMap::new();
    for c in &page.connects {
        if !shape_map.contains_key(&c.to_sheet) {
            continue;
        }
        let entry = edge_glue.entry(c.from_sheet).or_insert((None, None));
        if c.from_part == FROM_PART_BEGIN {
            entry.0 = Some(c.to_sheet);
        } else if c.from_part == FROM_PART_END {
            entry.1 = Some(c.to_sheet);
        }
    }

    // Build ordered list of 2D shapes with ancestors always emitted before descendants,
    // preserving page `top_level` z-order as much as possible.
    let mut ordered_2d: Vec<ShapeId> = Vec::with_capacity(page.shapes.len());
    let mut emitted_2d: HashSet<ShapeId> = HashSet::with_capacity(page.shapes.len());

    fn push_with_ancestors(
        sid: ShapeId,
        parent_of: &HashMap<ShapeId, ShapeId>,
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
            if let Some(&p) = parent_of.get(&cur) {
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
            push_with_ancestors(sid, &parent_of, &shape_map, &mut emitted_2d, &mut ordered_2d);
        }
    }
    for sh in &page.shapes {
        if !sh.is_1d {
            push_with_ancestors(sh.id, &parent_of, &shape_map, &mut emitted_2d, &mut ordered_2d);
        }
    }

    // Emit 2D vertices & containers.
    for sid in ordered_2d {
        let Some(&sh) = shape_map.get(&sid) else {
            continue;
        };
        let cell_id = format!("s{}", sh.id);
        let (abs_x, abs_y, w_px, h_px) = page_rect_px.get(&sid).copied().unwrap_or((0.0, 0.0, 0.0, 0.0));
        let (parent_cell_id, rel_x, rel_y) = if let Some(&pid) = parent_of.get(&sid) {
            let (px, py, _, _) = page_rect_px.get(&pid).copied().unwrap_or((0.0, 0.0, 0.0, 0.0));
            (format!("s{pid}"), abs_x - px, abs_y - py)
        } else {
            let lid = sh
                .layer_members
                .first()
                .and_then(|l| layer_cell_id.get(l))
                .cloned()
                .unwrap_or_else(|| default_layer_id.clone());
            (lid, abs_x, abs_y)
        };

        let style = build_vertex_style(doc, sh);
        let plain = resolved_shape_plain_text(doc, page_idx, sh);
        let html_label = encode_html_label(&plain);
        let has_wrapper = !sh.properties.is_empty() || first_nonempty_link(sh).is_some();

        buf.push_str("        ");
        if has_wrapper {
            emit_object_open(buf, &cell_id, &html_label, sh);
            let _ = write!(
                buf,
                "<mxCell style=\"{}\" vertex=\"1\" parent=\"{}\">",
                esc(&style),
                esc(&parent_cell_id)
            );
        } else {
            let _ = write!(
                buf,
                "<mxCell id=\"{}\" value=\"{}\" style=\"{}\" vertex=\"1\" parent=\"{}\">",
                esc(&cell_id),
                esc(&html_label),
                esc(&style),
                esc(&parent_cell_id)
            );
        }
        let _ = write!(
            buf,
            "<mxGeometry x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" as=\"geometry\"/>",
            fmt_num(rel_x),
            fmt_num(rel_y),
            fmt_num(w_px),
            fmt_num(h_px)
        );
        buf.push_str("</mxCell>");
        if has_wrapper {
            buf.push_str("</UserObject>");
        }
        buf.push('\n');
    }

    // Emit 1D connectors (edges) after 2D vertices.
    let mut emitted_1d: HashSet<ShapeId> = HashSet::new();
    let mut ordered_1d: Vec<ShapeId> = Vec::new();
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

    for sid in ordered_1d {
        let Some(&sh) = shape_map.get(&sid) else {
            continue;
        };
        let cell_id = format!("s{}", sh.id);
        let parent_cell_id = sh
            .layer_members
            .first()
            .and_then(|l| layer_cell_id.get(l))
            .cloned()
            .unwrap_or_else(|| default_layer_id.clone());

        let (src_opt, dst_opt) = edge_glue.get(&sid).copied().unwrap_or((None, None));
        let style = build_edge_style(doc, page, sh);
        let plain = resolved_shape_plain_text(doc, page_idx, sh);
        let html_label = encode_html_label(&plain);
        let has_wrapper = !sh.properties.is_empty() || first_nonempty_link(sh).is_some();
        let emit_child_label = !plain.is_empty();

        buf.push_str("        ");
        if has_wrapper {
            // Put empty label on wrapper when child edgeLabel holds the visual text (avoids duplicate text).
            let wrapper_lbl = if emit_child_label { "" } else { html_label.as_str() };
            emit_object_open(buf, &cell_id, wrapper_lbl, sh);
            let _ = write!(
                buf,
                "<mxCell style=\"{}\" edge=\"1\" parent=\"{}\"",
                esc(&style),
                esc(&parent_cell_id)
            );
        } else {
            let _ = write!(
                buf,
                "<mxCell id=\"{}\" style=\"{}\" edge=\"1\" parent=\"{}\"",
                esc(&cell_id),
                esc(&style),
                esc(&parent_cell_id)
            );
        }
        if let Some(src) = src_opt {
            let _ = write!(buf, " source=\"s{src}\"");
        }
        if let Some(dst) = dst_opt {
            let _ = write!(buf, " target=\"s{dst}\"");
        }
        buf.push('>');

        let l1d = sh.line_1d.unwrap_or_default();
        let wps = connector_interior_waypoints(sh);
        let need_src_pt = src_opt.is_none();
        let need_dst_pt = dst_opt.is_none();

        if !need_src_pt && !need_dst_pt && wps.is_empty() {
            buf.push_str("<mxGeometry relative=\"1\" as=\"geometry\"/>");
        } else {
            buf.push_str("<mxGeometry relative=\"1\" as=\"geometry\">");
            if need_src_pt {
                let sx = l1d.begin_x * PX_PER_IN;
                let sy = (page_h_in - l1d.begin_y) * PX_PER_IN;
                let _ = write!(
                    buf,
                    "<mxPoint x=\"{}\" y=\"{}\" as=\"sourcePoint\"/>",
                    fmt_num(sx),
                    fmt_num(sy)
                );
            }
            if need_dst_pt {
                let tx = l1d.end_x * PX_PER_IN;
                let ty = (page_h_in - l1d.end_y) * PX_PER_IN;
                let _ = write!(
                    buf,
                    "<mxPoint x=\"{}\" y=\"{}\" as=\"targetPoint\"/>",
                    fmt_num(tx),
                    fmt_num(ty)
                );
            }
            if !wps.is_empty() {
                buf.push_str("<Array as=\"points\">");
                for (wx, wy) in wps {
                    let px = wx * PX_PER_IN;
                    let py = (page_h_in - wy) * PX_PER_IN;
                    let _ = write!(buf, "<mxPoint x=\"{}\" y=\"{}\"/>", fmt_num(px), fmt_num(py));
                }
                buf.push_str("</Array>");
            }
            buf.push_str("</mxGeometry>");
        }

        buf.push_str("</mxCell>");
        if has_wrapper {
            buf.push_str("</UserObject>");
        }
        buf.push('\n');

        if emit_child_label {
            let lbl_style = build_edge_label_style(doc, sh);
            let _ = write!(
                buf,
                "        <mxCell id=\"{}_lbl\" value=\"{}\" style=\"{}\" vertex=\"1\" connectable=\"0\" parent=\"{}\"><mxGeometry relative=\"1\" as=\"geometry\"><mxPoint as=\"offset\"/></mxGeometry></mxCell>\n",
                esc(&cell_id),
                esc(&html_label),
                esc(&lbl_style),
                esc(&cell_id)
            );
        }
    }

    buf.push_str("      </root>\n");
    buf.push_str("    </mxGraphModel>");
}

fn page_tab_name(page: &Page, page_idx: usize) -> String {
    if page.name.trim().is_empty() {
        format!("Page-{}", page_idx + 1)
    } else {
        page.name.clone()
    }
}

fn emit_page(doc: &Diagram, page: &Page, page_idx: usize, buf: &mut String) {
    let page_name = page_tab_name(page, page_idx);
    let _ = write!(
        buf,
        "  <diagram id=\"page-{}\" name=\"{}\">\n    ",
        page_idx + 1,
        esc(&page_name)
    );
    emit_graph_model(doc, page, page_idx, buf);
    buf.push_str("\n  </diagram>\n");
}

/// JavaScript `encodeURIComponent`-compatible percent encoding for compressed draw.io payloads.
fn percent_encode_uri_component(input: &str) -> Vec<u8> {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = Vec::with_capacity(input.len().saturating_mul(2));
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')')
        {
            out.push(b);
        } else {
            out.push(b'%');
            out.push(HEX[(b >> 4) as usize]);
            out.push(HEX[(b & 0x0F) as usize]);
        }
    }
    out
}

/// Standard RFC 4648 base64 encoder with `=` padding (zero external dependencies).
fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn emit_page_compressed(
    doc: &Diagram,
    page: &Page,
    page_idx: usize,
    buf: &mut String,
) -> Result<(), DrawioError> {
    let mut model_xml = String::with_capacity(2048);
    emit_graph_model(doc, page, page_idx, &mut model_xml);
    if model_xml.len() > MAX_DRAWIO_MODEL_BYTES {
        return Err(DrawioError::Limit(
            "serialized <mxGraphModel> exceeds MAX_DRAWIO_MODEL_BYTES".into(),
        ));
    }
    let uri_encoded = percent_encode_uri_component(&model_xml);
    if uri_encoded.len() > MAX_DRAWIO_MODEL_BYTES {
        return Err(DrawioError::Limit(
            "percent-encoded <mxGraphModel> exceeds MAX_DRAWIO_MODEL_BYTES".into(),
        ));
    }
    let deflated = miniz_oxide::deflate::compress_to_vec(&uri_encoded, 6);
    let b64 = encode_base64(&deflated);
    let page_name = page_tab_name(page, page_idx);
    let _ = write!(
        buf,
        "  <diagram id=\"page-{}\" name=\"{}\">{}</diagram>\n",
        page_idx + 1,
        esc(&page_name),
        b64
    );
    Ok(())
}

/// Serializes `doc` into a clean, uncompressed draw.io `.drawio` (`<mxfile>`) XML stream.
pub fn write<W: Write>(doc: &Diagram, mut out: W) -> io::Result<W> {
    let mut buf = String::with_capacity(4096);
    buf.push_str(XML_HEAD);
    buf.push_str("<mxfile host=\"Atrium Officina Diagram\">\n");

    if doc.pages.is_empty() {
        let blank = Page::new(1, "Page-1");
        emit_page(doc, &blank, 0, &mut buf);
    } else {
        for (idx, page) in doc.pages.iter().enumerate() {
            emit_page(doc, page, idx, &mut buf);
        }
    }

    buf.push_str("</mxfile>\n");
    out.write_all(buf.as_bytes())?;
    Ok(out)
}

/// Serializes `doc` into standard compact draw.io `.drawio` (`<mxfile compressed="true">`)
/// where each `<diagram>` payload is `base64(raw_deflate(encodeURIComponent(<mxGraphModel>)))`.
///
/// Compiles unconditionally even under `--no-default-features` (zero XML/image parsers).
pub fn write_compressed(doc: &Diagram) -> Result<Vec<u8>, DrawioError> {
    if doc.pages.len() > MAX_PAGES {
        return Err(DrawioError::Limit("draw.io pages exceed MAX_PAGES".into()));
    }
    let mut buf = String::with_capacity(2048);
    buf.push_str(XML_HEAD);
    buf.push_str("<mxfile host=\"Atrium Officina Diagram\" compressed=\"true\">\n");

    if doc.pages.is_empty() {
        let blank = Page::new(1, "Page-1");
        emit_page_compressed(doc, &blank, 0, &mut buf)?;
    } else {
        for (idx, page) in doc.pages.iter().enumerate() {
            emit_page_compressed(doc, page, idx, &mut buf)?;
        }
    }

    buf.push_str("</mxfile>\n");
    Ok(buf.into_bytes())
}
