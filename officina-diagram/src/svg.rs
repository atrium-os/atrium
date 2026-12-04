//! Standalone interactive SVG export (`docs/spec/officina-diagram.md` §6.5).
//!
//! Serializes a page's [`DrawItem`] display list into clean, well-formed UTF-8 SVG
//! with `<desc>` document metadata, `<defs>` linear/radial gradients, semantic
//! `<g data-shape-id="..." data-shape-name="..." data-layer="..." data-prop-*>`
//! wrappers, XML-escaped `<title>` accessibility labels, safe allowlisted external
//! `<a href="..." target="_blank" rel="noopener noreferrer">` links, `<path>`
//! strokes (caps, joins, miter limits, dashes), and `<text>` elements.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use officina_text::layout::Fonts;
use officina_text::paint::Item as TextPaintItem;

use crate::draw::{dash_lengths_pt, draw_page, DrawItem, DrawOptions, DrawPaint};
use crate::geom::{FillRule, PathStep};
use crate::hyperlinks::{is_safe_external_url, resolve_hyperlink, HyperlinkTarget};
use crate::model::{
    Diagram, LineCap, LineJoin, Page, Rgba, Shape, ShapeId, MAX_INHERIT_DEPTH, MAX_NAME_BYTES,
};
use crate::units::PT_PER_IN;

/// Hard ceiling on `data-prop-*` attributes emitted per shape `<g>`.
const MAX_SVG_PROPS_PER_SHAPE: usize = 32;
/// Hard ceiling on distinct layer names joined into `data-layer="..."`.
const MAX_SVG_LAYERS_PER_SHAPE: usize = 16;
/// Hard ceiling on ASCII slug length for `data-prop-<slug>`.
const MAX_SVG_PROP_SLUG_BYTES: usize = 48;
/// Hard ceiling on attribute/title text byte length emitted into SVG metadata.
const MAX_SVG_META_BYTES: usize = 512;

/// Exports `doc.pages[page_idx]` as a self-contained, interactive UTF-8 SVG document.
///
/// - Emits `<desc>` metadata when `doc.title` is non-empty.
/// - Wraps each shape's rendered elements in a semantic
///   `<g data-shape-id="..." data-shape-name="..." [data-layer="..."] [data-prop-*="..."]>`
///   group with an XML-escaped `<title>` accessibility label.
/// - Wraps shapes carrying a validated external hyperlink (`https://`, `http://`,
///   or `mailto:` via [`resolve_hyperlink`]) in
///   `<a href="..." target="_blank" rel="noopener noreferrer">...</a>`, strictly
///   omitting disallowed schemes (`javascript:`, `file:`, `data:`).
/// - Preserves `opts.for_print` suppression of review comment pins, ruler guides,
///   and non-printing layers.
pub fn write_page_svg(doc: &Diagram, page_idx: usize, fonts: &dyn Fonts, opts: &DrawOptions) -> String {
    let Some(page) = doc.pages.get(page_idx) else {
        return String::new();
    };
    let w_pt = (finite_or(page.width_in, 11.0) * PT_PER_IN).clamp(1.0, 1e6);
    let h_pt = (finite_or(page.height_in, 8.5) * PT_PER_IN).clamp(1.0, 1e6);
    let items = draw_page(doc, page_idx, fonts, opts);

    let shape_map = build_shape_lookup(doc, page, opts.include_background);

    let mut defs = String::new();
    let mut body = String::new();
    let mut grad_id = 0u32;
    // One active semantic shape wrapper `(shape_id, has_anchor)` per opacity-group nesting level
    // so XML `<g>`/`<a>` tags remain strictly balanced across `PushGroup`/`PopGroup`.
    let mut active_shape_stack: Vec<Option<(ShapeId, bool)>> = vec![None];

    for item in &items {
        match item {
            DrawItem::PushGroup { opacity, .. } => {
                if let Some(slot) = active_shape_stack.last_mut() {
                    close_shape_wrapper(&mut body, slot);
                }
                let op = finite_or(*opacity as f64, 1.0).clamp(0.0, 1.0);
                let _ = writeln!(body, "<g opacity=\"{op:.4}\">");
                active_shape_stack.push(None);
            }
            DrawItem::PopGroup => {
                if let Some(slot) = active_shape_stack.last_mut() {
                    close_shape_wrapper(&mut body, slot);
                }
                if active_shape_stack.len() > 1 {
                    active_shape_stack.pop();
                    body.push_str("</g>\n");
                }
            }
            DrawItem::Path {
                shape_id,
                steps,
                fill_rule,
                fill,
                stroke,
            } => {
                let d = steps_to_svg_d(steps);
                if d.is_empty() {
                    continue;
                }
                if let Some(slot) = active_shape_stack.last_mut() {
                    sync_shape_wrapper(&mut body, slot, *shape_id, doc, &shape_map);
                }
                let _ = write!(body, "<path d=\"{d}\"");
                match fill {
                    None => body.push_str(" fill=\"none\""),
                    Some(DrawPaint::Solid(c)) => {
                        let (hex, a) = rgba_to_svg(*c);
                        let _ = write!(body, " fill=\"{hex}\"");
                        if a < 0.999 {
                            let _ = write!(body, " fill-opacity=\"{a:.4}\"");
                        }
                    }
                    Some(DrawPaint::Linear { stops, from, to }) => {
                        grad_id = grad_id.saturating_add(1);
                        let id = format!("lg{grad_id}");
                        let _ = writeln!(
                            defs,
                            "<linearGradient id=\"{id}\" gradientUnits=\"userSpaceOnUse\" x1=\"{:.3}\" y1=\"{:.3}\" x2=\"{:.3}\" y2=\"{:.3}\">",
                            finite_or(from.0, 0.0),
                            finite_or(from.1, 0.0),
                            finite_or(to.0, 0.0),
                            finite_or(to.1, 0.0),
                        );
                        for &(pos, col) in stops {
                            let (hex, a) = rgba_to_svg(col);
                            let pct = finite_or(pos as f64, 0.0).clamp(0.0, 1.0) * 100.0;
                            let _ = writeln!(
                                defs,
                                "  <stop offset=\"{pct:.2}%\" stop-color=\"{hex}\" stop-opacity=\"{a:.4}\"/>"
                            );
                        }
                        defs.push_str("</linearGradient>\n");
                        let _ = write!(body, " fill=\"url(#{id})\"");
                    }
                    Some(DrawPaint::Radial {
                        stops,
                        center,
                        radius,
                    }) => {
                        grad_id = grad_id.saturating_add(1);
                        let id = format!("rg{grad_id}");
                        let _ = writeln!(
                            defs,
                            "<radialGradient id=\"{id}\" gradientUnits=\"userSpaceOnUse\" cx=\"{:.3}\" cy=\"{:.3}\" r=\"{:.3}\">",
                            finite_or(center.0, 0.0),
                            finite_or(center.1, 0.0),
                            finite_or(*radius, 1.0).max(0.0),
                        );
                        for &(pos, col) in stops {
                            let (hex, a) = rgba_to_svg(col);
                            let pct = finite_or(pos as f64, 0.0).clamp(0.0, 1.0) * 100.0;
                            let _ = writeln!(
                                defs,
                                "  <stop offset=\"{pct:.2}%\" stop-color=\"{hex}\" stop-opacity=\"{a:.4}\"/>"
                            );
                        }
                        defs.push_str("</radialGradient>\n");
                        let _ = write!(body, " fill=\"url(#{id})\"");
                    }
                }
                if *fill_rule == FillRule::EvenOdd && fill.is_some() {
                    body.push_str(" fill-rule=\"evenodd\"");
                }
                if let Some(st) = stroke {
                    let (hex, a) = rgba_to_svg(st.color);
                    let sw = finite_or(st.width_pt, 0.75).max(0.0);
                    let _ = write!(body, " stroke=\"{hex}\" stroke-width=\"{sw:.3}\"");
                    if a < 0.999 {
                        let _ = write!(body, " stroke-opacity=\"{a:.4}\"");
                    }
                    match st.cap {
                        LineCap::Butt => {}
                        LineCap::Round => body.push_str(" stroke-linecap=\"round\""),
                        LineCap::Square => body.push_str(" stroke-linecap=\"square\""),
                    }
                    match st.join {
                        LineJoin::Miter => {
                            let ml = finite_or(st.miter_limit, 4.0).max(1.0);
                            if (ml - 4.0).abs() > 1e-3 {
                                let _ = write!(body, " stroke-miterlimit=\"{ml:.2}\"");
                            }
                        }
                        LineJoin::Round => body.push_str(" stroke-linejoin=\"round\""),
                        LineJoin::Bevel => body.push_str(" stroke-linejoin=\"bevel\""),
                    }
                    if let Some((lens, phase)) = dash_lengths_pt(&st.dash, sw) {
                        body.push_str(" stroke-dasharray=\"");
                        for (i, v) in lens.iter().enumerate() {
                            if i > 0 {
                                body.push(',');
                            }
                            let _ = write!(body, "{:.2}", finite_or(*v, 1.0).max(0.0));
                        }
                        body.push('"');
                        let ph = finite_or(phase, 0.0);
                        if ph.abs() > 1e-3 {
                            let _ = write!(body, " stroke-dashoffset=\"{ph:.2}\"");
                        }
                    }
                }
                body.push_str("/>\n");
            }
            DrawItem::Image {
                shape_id,
                xf,
                w_pt: iw,
                h_pt: ih,
                ..
            } => {
                if let Some(slot) = active_shape_stack.last_mut() {
                    sync_shape_wrapper(&mut body, slot, *shape_id, doc, &shape_map);
                }
                // Emit placeholder bounds box when image bytes are not embedded as data URI.
                let _ = writeln!(
                    body,
                    "<rect width=\"{:.3}\" height=\"{:.3}\" fill=\"#e5e7eb\" stroke=\"#9ca3af\" transform=\"matrix({:.6} {:.6} {:.6} {:.6} {:.3} {:.3})\"/>",
                    finite_or(*iw, 0.0).max(0.0),
                    finite_or(*ih, 0.0).max(0.0),
                    finite_or(xf[0], 1.0),
                    finite_or(xf[1], 0.0),
                    finite_or(xf[2], 0.0),
                    finite_or(xf[3], 1.0),
                    finite_or(xf[4], 0.0),
                    finite_or(xf[5], 0.0),
                );
            }
            DrawItem::Text {
                shape_id,
                xf,
                items: titems,
                ..
            } => {
                if let Some(slot) = active_shape_stack.last_mut() {
                    sync_shape_wrapper(&mut body, slot, Some(*shape_id), doc, &shape_map);
                }
                let lu = officina_text::LU as f64;
                // `xf` maps layout units to points; convert to point-scaled matrix so font-size is in pt.
                let m = [
                    finite_or(xf[0] * lu, 1.0),
                    finite_or(xf[1] * lu, 0.0),
                    finite_or(xf[2] * lu, 0.0),
                    finite_or(xf[3] * lu, 1.0),
                    finite_or(xf[4], 0.0),
                    finite_or(xf[5], 0.0),
                ];
                let _ = writeln!(
                    body,
                    "<g transform=\"matrix({:.6} {:.6} {:.6} {:.6} {:.3} {:.3})\">",
                    m[0], m[1], m[2], m[3], m[4], m[5]
                );
                for ti in titems {
                    match ti {
                        TextPaintItem::Rect {
                            x,
                            y,
                            w,
                            h,
                            color,
                        } => {
                            let _ = writeln!(
                                body,
                                "  <rect x=\"{:.3}\" y=\"{:.3}\" width=\"{:.3}\" height=\"{:.3}\" fill=\"#{:06x}\"/>",
                                *x as f64 / lu,
                                *y as f64 / lu,
                                (*w as f64 / lu).max(0.0),
                                (*h as f64 / lu).max(0.0),
                                color & 0x00FF_FFFF
                            );
                        }
                        TextPaintItem::Glyphs(run) => {
                            if run.text.is_empty() {
                                continue;
                            }
                            let x_pt = run.x as f64 / lu;
                            let y_pt = run.y as f64 / lu;
                            let sz_pt = (run.size as f64 / lu).max(1.0);
                            let esc = escape_xml(&run.text);
                            let _ = writeln!(
                                body,
                                "  <text x=\"{x_pt:.3}\" y=\"{y_pt:.3}\" font-family=\"IBM Plex Sans, sans-serif\" font-size=\"{sz_pt:.2}\" fill=\"#{:06x}\">{esc}</text>",
                                run.color & 0x00FF_FFFF
                            );
                        }
                        _ => {}
                    }
                }
                body.push_str("</g>\n");
            }
        }
    }

    // Close all open semantic shape wrappers and any unclosed opacity groups.
    while let Some(mut slot) = active_shape_stack.pop() {
        close_shape_wrapper(&mut body, &mut slot);
        if !active_shape_stack.is_empty() {
            body.push_str("</g>\n");
        }
    }

    let mut svg = String::with_capacity(body.len() + defs.len() + 320);
    let _ = writeln!(
        svg,
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{w_pt:.2}pt\" height=\"{h_pt:.2}pt\" viewBox=\"0 0 {w_pt:.2} {h_pt:.2}\">"
    );
    let title_trimmed = doc.title.trim();
    if !title_trimmed.is_empty() {
        let bounded = truncate_utf8(title_trimmed, MAX_NAME_BYTES);
        let esc = escape_xml(bounded);
        if !esc.is_empty() {
            let _ = writeln!(svg, "<desc>{esc}</desc>");
        }
    }
    if !defs.is_empty() {
        svg.push_str("<defs>\n");
        svg.push_str(&defs);
        svg.push_str("</defs>\n");
    }
    svg.push_str(&body);
    svg.push_str("</svg>\n");
    svg
}

fn build_shape_lookup<'a>(
    doc: &'a Diagram,
    fg: &'a Page,
    include_background: bool,
) -> HashMap<ShapeId, (&'a Page, &'a Shape)> {
    let mut map = HashMap::with_capacity(fg.shapes.len());
    if include_background {
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        seen.insert(fg.id);
        let mut cur = fg.back_page;
        while let Some(bid) = cur {
            if chain.len() >= MAX_INHERIT_DEPTH || !seen.insert(bid) {
                break;
            }
            if let Some(bp) = doc.pages.iter().find(|p| p.id == bid) {
                chain.push(bp);
                cur = bp.back_page;
            } else {
                break;
            }
        }
        for bp in chain.into_iter().rev() {
            for s in &bp.shapes {
                map.insert(s.id, (bp, s));
            }
        }
    }
    for s in &fg.shapes {
        map.insert(s.id, (fg, s));
    }
    map
}

fn close_shape_wrapper(body: &mut String, active: &mut Option<(ShapeId, bool)>) {
    if let Some((_, has_link)) = active.take() {
        if has_link {
            body.push_str("</a>\n");
        }
        body.push_str("</g>\n");
    }
}

fn sync_shape_wrapper<'a>(
    body: &mut String,
    active: &mut Option<(ShapeId, bool)>,
    next_sid: Option<ShapeId>,
    doc: &Diagram,
    shape_map: &HashMap<ShapeId, (&'a Page, &'a Shape)>,
) {
    let cur_sid = active.map(|(sid, _)| sid);
    if cur_sid == next_sid {
        return;
    }
    close_shape_wrapper(body, active);

    let Some(sid) = next_sid else {
        return;
    };
    let Some(&(owner_page, shape)) = shape_map.get(&sid) else {
        return;
    };

    let shape_name = escape_xml(truncate_utf8(shape.name.trim(), MAX_SVG_META_BYTES));
    let _ = write!(
        body,
        "<g data-shape-id=\"{sid}\" data-shape-name=\"{shape_name}\""
    );

    // Emit comma-separated layer names when the shape is assigned to named layers.
    if !shape.layer_members.is_empty() && !owner_page.layers.is_empty() {
        let mut layer_names: Vec<&str> = Vec::new();
        for &lid in &shape.layer_members {
            if layer_names.len() >= MAX_SVG_LAYERS_PER_SHAPE {
                break;
            }
            if let Some(layer) = owner_page.layers.iter().find(|l| l.id == lid) {
                let trimmed = layer.name.trim();
                if !trimmed.is_empty() && !layer_names.contains(&trimmed) {
                    layer_names.push(trimmed);
                }
            }
        }
        if !layer_names.is_empty() {
            let joined = layer_names.join(", ");
            let esc_layers = escape_xml(truncate_utf8(&joined, MAX_SVG_META_BYTES));
            if !esc_layers.is_empty() {
                let _ = write!(body, " data-layer=\"{esc_layers}\"");
            }
        }
    }

    // Emit bounded, sanitized, deduplicated `data-prop-<ascii_slug>` attributes.
    if !shape.properties.is_empty() {
        let mut emitted = 0usize;
        let mut seen_slugs: HashSet<String> = HashSet::new();
        for prop in &shape.properties {
            if emitted >= MAX_SVG_PROPS_PER_SHAPE {
                break;
            }
            if prop.invisible {
                continue;
            }
            let raw_key = if !prop.name.trim().is_empty() {
                prop.name.as_str()
            } else {
                prop.label.as_str()
            };
            let slug = sanitize_prop_slug(raw_key);
            if slug.is_empty() || !seen_slugs.insert(slug.clone()) {
                continue;
            }
            let esc_val = escape_xml(truncate_utf8(&prop.value, MAX_SVG_META_BYTES));
            let _ = write!(body, " data-prop-{slug}=\"{esc_val}\"");
            emitted += 1;
        }
    }
    body.push_str(">\n");

    // Accessibility `<title>` label: prefer visible text, falling back to shape name.
    let plain = shape.text.plain_string();
    let label_src = if !plain.trim().is_empty() {
        plain.trim()
    } else {
        shape.name.trim()
    };
    if !label_src.is_empty() {
        let esc_title = escape_xml(truncate_utf8(label_src, MAX_SVG_META_BYTES));
        if !esc_title.is_empty() {
            let _ = writeln!(body, "<title>{esc_title}</title>");
        }
    }

    // Wrap shape contents in `<a href="..." target="_blank" rel="noopener noreferrer">`
    // ONLY when `resolve_hyperlink` returns a safe allowlisted external URL.
    let mut has_link = false;
    for link in &shape.hyperlinks {
        if let Some(HyperlinkTarget::ExternalUrl(url)) = resolve_hyperlink(doc, link) {
            if is_safe_external_url(&url) {
                let esc_href = escape_xml(&url);
                let _ = writeln!(
                    body,
                    "<a href=\"{esc_href}\" target=\"_blank\" rel=\"noopener noreferrer\">"
                );
                has_link = true;
                break;
            }
        }
    }

    *active = Some((sid, has_link));
}

/// Converts a [`ShapeProperty`] name/label into a strictly valid, bounded ASCII XML attribute
/// suffix (`[a-z0-9-]`, no leading/trailing/consecutive hyphens, max [`MAX_SVG_PROP_SLUG_BYTES`]).
fn sanitize_prop_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_SVG_PROP_SLUG_BYTES));
    let mut prev_dash = true;
    for ch in raw.chars() {
        if out.len() >= MAX_SVG_PROP_SLUG_BYTES {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if matches!(ch, ' ' | '_' | '-' | '.' | '/') {
            if !prev_dash {
                out.push('-');
                prev_dash = true;
            }
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn finite_or(v: f64, fallback: f64) -> f64 {
    if v.is_finite() {
        v
    } else {
        fallback
    }
}

fn steps_to_svg_d(steps: &[PathStep]) -> String {
    let mut d = String::new();
    for &st in steps {
        match st {
            PathStep::MoveTo(x, y) => {
                if x.is_finite() && y.is_finite() {
                    let _ = write!(d, "M{x:.3} {y:.3} ");
                }
            }
            PathStep::LineTo(x, y) => {
                if x.is_finite() && y.is_finite() {
                    let _ = write!(d, "L{x:.3} {y:.3} ");
                }
            }
            PathStep::CubicTo(x1, y1, x2, y2, x3, y3) => {
                if x1.is_finite()
                    && y1.is_finite()
                    && x2.is_finite()
                    && y2.is_finite()
                    && x3.is_finite()
                    && y3.is_finite()
                {
                    let _ = write!(d, "C{x1:.3} {y1:.3} {x2:.3} {y2:.3} {x3:.3} {y3:.3} ");
                }
            }
            PathStep::Close => d.push_str("Z "),
        }
    }
    d.trim_end().to_string()
}

fn rgba_to_svg(c: Rgba) -> (String, f64) {
    let r = (c >> 24) & 0xFF;
    let g = (c >> 16) & 0xFF;
    let b = (c >> 8) & 0xFF;
    let a = (c & 0xFF) as f64 / 255.0;
    (format!("#{r:02x}{g:02x}{b:02x}"), a)
}

fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // Strip characters disallowed in XML 1.0 text/attributes.
            c if (c < '\x20' && !matches!(c, '\t' | '\n' | '\r'))
                || c == '\u{FFFE}'
                || c == '\u{FFFF}' => {}
            c => out.push(c),
        }
    }
    out
}
