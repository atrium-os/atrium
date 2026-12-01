//! Standalone SVG 1.1 export (`docs/spec/officina-diagram.md` §6.5).
//!
//! Serializes a page's [`DrawItem`] display list into clean, well-formed UTF-8 SVG
//! with `<defs>` linear/radial gradients, `<g>` opacity groups, `<path>` strokes
//! (caps, joins, miter limits, dashes), and `<text>` elements.

use std::fmt::Write as _;

use officina_text::layout::Fonts;
use officina_text::paint::Item as TextPaintItem;

use crate::draw::{dash_lengths_pt, draw_page, DrawItem, DrawOptions, DrawPaint};
use crate::geom::{FillRule, PathStep};
use crate::model::{Diagram, LineCap, LineJoin, Rgba};
use crate::units::PT_PER_IN;

/// Exports `doc.pages[page_idx]` as a self-contained UTF-8 SVG 1.1 document.
pub fn write_page_svg(doc: &Diagram, page_idx: usize, fonts: &dyn Fonts, opts: &DrawOptions) -> String {
    let Some(page) = doc.pages.get(page_idx) else {
        return String::new();
    };
    let w_pt = (page.width_in * PT_PER_IN).max(1.0);
    let h_pt = (page.height_in * PT_PER_IN).max(1.0);
    let items = draw_page(doc, page_idx, fonts, opts);

    let mut defs = String::new();
    let mut body = String::new();
    let mut grad_id = 0u32;

    for item in &items {
        match item {
            DrawItem::PushGroup { opacity, .. } => {
                let _ = writeln!(body, "<g opacity=\"{opacity:.4}\">");
            }
            DrawItem::PopGroup => {
                body.push_str("</g>\n");
            }
            DrawItem::Path { steps, fill_rule, fill, stroke, .. } => {
                let d = steps_to_svg_d(steps);
                if d.is_empty() {
                    continue;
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
                        grad_id += 1;
                        let id = format!("lg{grad_id}");
                        let _ = writeln!(
                            defs,
                            "<linearGradient id=\"{id}\" gradientUnits=\"userSpaceOnUse\" x1=\"{:.3}\" y1=\"{:.3}\" x2=\"{:.3}\" y2=\"{:.3}\">",
                            from.0, from.1, to.0, to.1
                        );
                        for &(pos, col) in stops {
                            let (hex, a) = rgba_to_svg(col);
                            let _ = writeln!(
                                defs,
                                "  <stop offset=\"{:.2}%\" stop-color=\"{hex}\" stop-opacity=\"{a:.4}\"/>",
                                pos * 100.0
                            );
                        }
                        defs.push_str("</linearGradient>\n");
                        let _ = write!(body, " fill=\"url(#{id})\"");
                    }
                    Some(DrawPaint::Radial { stops, center, radius }) => {
                        grad_id += 1;
                        let id = format!("rg{grad_id}");
                        let _ = writeln!(
                            defs,
                            "<radialGradient id=\"{id}\" gradientUnits=\"userSpaceOnUse\" cx=\"{:.3}\" cy=\"{:.3}\" r=\"{:.3}\">",
                            center.0, center.1, radius
                        );
                        for &(pos, col) in stops {
                            let (hex, a) = rgba_to_svg(col);
                            let _ = writeln!(
                                defs,
                                "  <stop offset=\"{:.2}%\" stop-color=\"{hex}\" stop-opacity=\"{a:.4}\"/>",
                                pos * 100.0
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
                    let _ = write!(body, " stroke=\"{hex}\" stroke-width=\"{:.3}\"", st.width_pt);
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
                            if (st.miter_limit - 4.0).abs() > 1e-3 {
                                let _ = write!(body, " stroke-miterlimit=\"{:.2}\"", st.miter_limit);
                            }
                        }
                        LineJoin::Round => body.push_str(" stroke-linejoin=\"round\""),
                        LineJoin::Bevel => body.push_str(" stroke-linejoin=\"bevel\""),
                    }
                    if let Some((lens, phase)) = dash_lengths_pt(&st.dash, st.width_pt) {
                        body.push_str(" stroke-dasharray=\"");
                        for (i, v) in lens.iter().enumerate() {
                            if i > 0 {
                                body.push(',');
                            }
                            let _ = write!(body, "{v:.2}");
                        }
                        body.push('"');
                        if phase.abs() > 1e-3 {
                            let _ = write!(body, " stroke-dashoffset=\"{phase:.2}\"");
                        }
                    }
                }
                body.push_str("/>\n");
            }
            DrawItem::Image { xf, w_pt: iw, h_pt: ih, .. } => {
                // Emit placeholder bounds box when image bytes are not embedded as data URI.
                let _ = writeln!(
                    body,
                    "<rect width=\"{iw:.3}\" height=\"{ih:.3}\" fill=\"#e5e7eb\" stroke=\"#9ca3af\" transform=\"matrix({:.6} {:.6} {:.6} {:.6} {:.3} {:.3})\"/>",
                    xf[0], xf[1], xf[2], xf[3], xf[4], xf[5]
                );
            }
            DrawItem::Text { xf, items: titems, .. } => {
                let lu = officina_text::LU as f64;
                // `xf` maps layout units to points; convert to point-scaled matrix so font-size is in pt.
                let m = [xf[0] * lu, xf[1] * lu, xf[2] * lu, xf[3] * lu, xf[4], xf[5]];
                let _ = writeln!(
                    body,
                    "<g transform=\"matrix({:.6} {:.6} {:.6} {:.6} {:.3} {:.3})\">",
                    m[0], m[1], m[2], m[3], m[4], m[5]
                );
                for ti in titems {
                    match ti {
                        TextPaintItem::Rect { x, y, w, h, color } => {
                            let _ = writeln!(
                                body,
                                "  <rect x=\"{:.3}\" y=\"{:.3}\" width=\"{:.3}\" height=\"{:.3}\" fill=\"#{:06x}\"/>",
                                *x as f64 / lu,
                                *y as f64 / lu,
                                *w as f64 / lu,
                                *h as f64 / lu,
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

    let mut svg = String::with_capacity(body.len() + defs.len() + 256);
    let _ = writeln!(
        svg,
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{w_pt:.2}pt\" height=\"{h_pt:.2}pt\" viewBox=\"0 0 {w_pt:.2} {h_pt:.2}\">"
    );
    if !defs.is_empty() {
        svg.push_str("<defs>\n");
        svg.push_str(&defs);
        svg.push_str("</defs>\n");
    }
    svg.push_str(&body);
    svg.push_str("</svg>\n");
    svg
}

fn steps_to_svg_d(steps: &[PathStep]) -> String {
    let mut d = String::new();
    for &st in steps {
        match st {
            PathStep::MoveTo(x, y) => {
                let _ = write!(d, "M{x:.3} {y:.3} ");
            }
            PathStep::LineTo(x, y) => {
                let _ = write!(d, "L{x:.3} {y:.3} ");
            }
            PathStep::CubicTo(x1, y1, x2, y2, x3, y3) => {
                let _ = write!(d, "C{x1:.3} {y1:.3} {x2:.3} {y2:.3} {x3:.3} {y3:.3} ");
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
            c => out.push(c),
        }
    }
    out
}
