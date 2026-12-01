//! `.odg` (ODF 1.3 Drawing) writer: serializes an [`officina_diagram::Diagram`]
//! into a standalone OpenDocument Graphics ZIP package.
//!
//! Compiles unconditionally (`--no-default-features` safe, zero XML/image parsers).

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::{self, Write};

use officina_diagram::geom::{apply, lower_shape_geoms, mul, shape_to_parent, Affine2D, PathStep, IDENTITY};
use officina_diagram::model::*;
use officina_diagram::shapesheet::{resolve_geoms, resolve_style};
use officina_diagram::units::MM_PER_IN;

use super::MIME_ODG;
use crate::xml::esc;
use crate::zip::ZipWriter;

const HEAD: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n";
const NS: &str = r#"xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0" xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0" xmlns:xlink="http://www.w3.org/1999/xlink" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:meta="urn:oasis:names:tc:opendocument:xmlns:meta:1.0" xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0" xmlns:loext="urn:org:documentfoundation:names:experimental:office:xmlns:loext:1.0" office:version="1.3""#;

fn cm_in(inches: f64) -> String {
    let cm = if inches.is_finite() {
        ((inches * (MM_PER_IN / 10.0)) * 10_000.0).round() / 10_000.0
    } else {
        0.0
    };
    format!("{cm}cm")
}

fn pt_str(pt: f64) -> String {
    let v = if pt.is_finite() {
        (pt.max(0.0) * 100.0).round() / 100.0
    } else {
        0.0
    };
    format!("{v}pt")
}

fn hex_rgba(c: Rgba) -> String {
    format!("#{:06x}", (c >> 8) & 0x00FF_FFFF)
}

fn ext_for_mime(mime: &str) -> &'static str {
    match mime.to_ascii_lowercase().as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/svg+xml" => "svg",
        "image/bmp" => "bmp",
        "image/webp" => "webp",
        "image/tiff" => "tif",
        _ => "bin",
    }
}

/// Deduplicated automatic styles for `content.xml` or `styles.xml`.
struct AutoStyles {
    prefix: &'static str,
    xml: String,
    keys: HashMap<String, String>,
    counts: HashMap<&'static str, usize>,
}

impl AutoStyles {
    fn new(prefix: &'static str) -> Self {
        Self {
            prefix,
            xml: String::new(),
            keys: HashMap::new(),
            counts: HashMap::new(),
        }
    }

    fn style(&mut self, family: &str, short: &'static str, body: &str) -> String {
        let key = format!("{family}|{body}");
        if let Some(n) = self.keys.get(&key) {
            return n.clone();
        }
        let c = self.counts.entry(short).or_insert(0);
        *c += 1;
        let name = format!("{}{short}{c}", self.prefix);
        let _ = write!(
            self.xml,
            r#"<style:style style:name="{name}" style:family="{family}">{body}</style:style>"#
        );
        self.keys.insert(key, name.clone());
        name
    }
}

struct OdgWriter<'d> {
    doc: &'d Diagram,
    common: String,
    common_keys: HashMap<String, String>,
    fonts: Vec<String>,
    font_set: HashSet<String>,
    media_paths: HashMap<MediaId, String>,
    files: Vec<(String, Vec<u8>, String)>,
}

impl<'d> OdgWriter<'d> {
    fn new(doc: &'d Diagram) -> Self {
        let mut w = Self {
            doc,
            common: String::new(),
            common_keys: HashMap::new(),
            fonts: Vec::new(),
            font_set: HashSet::new(),
            media_paths: HashMap::new(),
            files: Vec::new(),
        };
        w.note_font(&doc.theme.major_font);
        w.note_font(&doc.theme.minor_font);
        w
    }

    fn note_font(&mut self, name: &str) {
        let n = name.trim();
        if !n.is_empty() && self.font_set.insert(n.to_string()) {
            self.fonts.push(n.to_string());
        }
    }

    fn rgba(&self, c: Color) -> Rgba {
        c.resolve(&self.doc.theme, &self.doc.palette)
    }

    fn common(&mut self, kind: &str, key: String, make: impl FnOnce(&str) -> String) -> String {
        if let Some(n) = self.common_keys.get(&key) {
            return n.clone();
        }
        let name = format!("{kind}_{}", self.common_keys.len() + 1);
        let x = make(&name);
        self.common.push_str(&x);
        self.common_keys.insert(key, name.clone());
        name
    }

    fn media_path(&mut self, id: MediaId) -> Option<String> {
        if let Some(p) = self.media_paths.get(&id) {
            return Some(p.clone());
        }
        let item = self.doc.media(id)?;
        let ext = ext_for_mime(&item.mime);
        let path = format!("Pictures/media{id}.{ext}");
        self.files.push((path.clone(), item.bytes.clone(), item.mime.clone()));
        self.media_paths.insert(id, path.clone());
        Some(path)
    }

    fn fill_attrs(&mut self, fill: &Fill) -> String {
        match fill {
            Fill::None => r#" draw:fill="none""#.into(),
            Fill::Solid(c) => {
                let v = self.rgba(*c);
                let a = v & 0xFF;
                let op = if a < 255 {
                    format!(r#" draw:opacity="{}%""#, (a as f64 * 100.0 / 255.0).round())
                } else {
                    String::new()
                };
                format!(r#" draw:fill="solid" draw:fill-color="{}"{op}"#, hex_rgba(v))
            }
            Fill::Linear { stops, angle_deg } => {
                if stops.is_empty() {
                    return r#" draw:fill="none""#.into();
                }
                let cols: Vec<(f32, Rgba)> = stops
                    .iter()
                    .map(|s| (s.pos.clamp(0.0, 1.0), self.rgba(s.color)))
                    .collect();
                let odf_angle = (angle_deg + 90.0).rem_euclid(360.0);
                let first = cols[0].1;
                let last = cols.last().map_or(first, |x| x.1);
                let key = format!("lg:{cols:?}:{:.2}", odf_angle);
                let name = self.common("Gradient", key, |name| {
                    let mut s = format!(
                        r#"<draw:gradient draw:name="{name}" draw:style="linear" draw:cx="50%" draw:cy="50%" draw:start-color="{}" draw:end-color="{}" draw:start-intensity="100%" draw:end-intensity="100%" draw:angle="{:.2}deg" draw:border="0%">"#,
                        hex_rgba(first),
                        hex_rgba(last),
                        odf_angle
                    );
                    if cols.len() > 2 {
                        for &(pos, col) in &cols {
                            let _ = write!(
                                s,
                                r#"<loext:gradient-stop svg:offset="{pos:.4}" loext:color-type="rgb" loext:color-value="{}"/>"#,
                                hex_rgba(col)
                            );
                        }
                    }
                    s.push_str("</draw:gradient>");
                    s
                });
                format!(
                    r#" draw:fill="gradient" draw:fill-color="{}" draw:fill-gradient-name="{name}""#,
                    hex_rgba(first)
                )
            }
            Fill::Radial { stops, cx, cy, .. } => {
                if stops.is_empty() {
                    return r#" draw:fill="none""#.into();
                }
                // ODF radial start-color is outside, end-color is center.
                let cols: Vec<(f32, Rgba)> = stops
                    .iter()
                    .rev()
                    .map(|s| (1.0 - s.pos.clamp(0.0, 1.0), self.rgba(s.color)))
                    .collect();
                let first = cols[0].1;
                let last = cols.last().map_or(first, |x| x.1);
                let cx_pct = (cx.clamp(0.0, 1.0) * 100.0).round() as i32;
                let cy_pct = ((1.0 - cy.clamp(0.0, 1.0)) * 100.0).round() as i32;
                let key = format!("rg:{cols:?}:{cx_pct}:{cy_pct}");
                let name = self.common("Gradient", key, |name| {
                    let mut s = format!(
                        r#"<draw:gradient draw:name="{name}" draw:style="radial" draw:cx="{cx_pct}%" draw:cy="{cy_pct}%" draw:start-color="{}" draw:end-color="{}" draw:start-intensity="100%" draw:end-intensity="100%" draw:angle="0deg" draw:border="0%">"#,
                        hex_rgba(first),
                        hex_rgba(last)
                    );
                    if cols.len() > 2 {
                        for &(pos, col) in &cols {
                            let _ = write!(
                                s,
                                r#"<loext:gradient-stop svg:offset="{pos:.4}" loext:color-type="rgb" loext:color-value="{}"/>"#,
                                hex_rgba(col)
                            );
                        }
                    }
                    s.push_str("</draw:gradient>");
                    s
                });
                format!(
                    r#" draw:fill="gradient" draw:fill-color="{}" draw:fill-gradient-name="{name}""#,
                    hex_rgba(last)
                )
            }
            Fill::Hatch { pattern, fg, bg, spacing_in } => {
                let fgc = self.rgba(*fg);
                let (hstyle, hrot) = match pattern {
                    HatchPattern::Horizontal => ("single", "0deg"),
                    HatchPattern::Vertical => ("single", "90deg"),
                    HatchPattern::Diag45 => ("single", "45deg"),
                    HatchPattern::Diag135 => ("single", "135deg"),
                    HatchPattern::Cross => ("double", "0deg"),
                    HatchPattern::CrossDiag => ("double", "45deg"),
                };
                let dist = cm_in(spacing_in.max(0.02));
                let key = format!("ht:{hstyle}:{hrot}:{fgc:08x}:{dist}");
                let name = self.common("Hatch", key, |name| {
                    format!(
                        r#"<draw:hatch draw:name="{name}" draw:style="{hstyle}" draw:color="{}" draw:distance="{dist}" draw:rotation="{hrot}"/>"#,
                        hex_rgba(fgc)
                    )
                });
                match bg {
                    Some(bgc) => {
                        let bgv = self.rgba(*bgc);
                        format!(
                            r#" draw:fill="hatch" draw:fill-hatch-name="{name}" draw:fill-hatch-solid="true" draw:fill-color="{}""#,
                            hex_rgba(bgv)
                        )
                    }
                    None => format!(r#" draw:fill="hatch" draw:fill-hatch-name="{name}" draw:fill-hatch-solid="false""#),
                }
            }
            Fill::Picture { media, .. } => match self.media_path(*media) {
                Some(path) => {
                    let name = self.common("Picture", format!("pic:{path}"), |name| {
                        format!(
                            r#"<draw:fill-image draw:name="{name}" xlink:href="{path}" xlink:type="simple" xlink:show="embed" xlink:actuate="onLoad"/>"#
                        )
                    });
                    format!(r#" draw:fill="bitmap" draw:fill-image-name="{name}" style:repeat="stretch""#)
                }
                None => r#" draw:fill="none""#.into(),
            },
        }
    }

    fn stroke_attrs(&mut self, st: &Stroke) -> String {
        let Some(c) = st.color else {
            return r#" draw:stroke="none""#.into();
        };
        if st.width_pt <= 0.0 {
            return r#" draw:stroke="none""#.into();
        }
        let v = self.rgba(c);
        let mut s = String::new();
        match &st.dash {
            DashPattern::Solid => s.push_str(r#" draw:stroke="solid""#),
            DashPattern::Dot => {
                let name = self.common("Dash", "dot".into(), |name| {
                    format!(r#"<draw:stroke-dash draw:name="{name}" draw:display-name="Dot" draw:style="rect" draw:dots1="1" draw:dots1-length="100%" draw:distance="200%"/>"#)
                });
                let _ = write!(s, r#" draw:stroke="dash" draw:stroke-dash="{name}""#);
            }
            DashPattern::Dash => {
                let name = self.common("Dash", "dash".into(), |name| {
                    format!(r#"<draw:stroke-dash draw:name="{name}" draw:display-name="Dash" draw:style="rect" draw:dots1="1" draw:dots1-length="400%" draw:distance="300%"/>"#)
                });
                let _ = write!(s, r#" draw:stroke="dash" draw:stroke-dash="{name}""#);
            }
            DashPattern::LongDash => {
                let name = self.common("Dash", "longdash".into(), |name| {
                    format!(r#"<draw:stroke-dash draw:name="{name}" draw:display-name="Long Dash" draw:style="rect" draw:dots1="1" draw:dots1-length="800%" draw:distance="300%"/>"#)
                });
                let _ = write!(s, r#" draw:stroke="dash" draw:stroke-dash="{name}""#);
            }
            DashPattern::DashDot => {
                let name = self.common("Dash", "dashdot".into(), |name| {
                    format!(r#"<draw:stroke-dash draw:name="{name}" draw:display-name="Dash Dot" draw:style="rect" draw:dots1="1" draw:dots1-length="400%" draw:dots2="1" draw:dots2-length="100%" draw:distance="200%"/>"#)
                });
                let _ = write!(s, r#" draw:stroke="dash" draw:stroke-dash="{name}""#);
            }
            DashPattern::DashDotDot => {
                let name = self.common("Dash", "dashdotdot".into(), |name| {
                    format!(r#"<draw:stroke-dash draw:name="{name}" draw:display-name="Dash Dot Dot" draw:style="rect" draw:dots1="1" draw:dots1-length="400%" draw:dots2="2" draw:dots2-length="100%" draw:distance="200%"/>"#)
                });
                let _ = write!(s, r#" draw:stroke="dash" draw:stroke-dash="{name}""#);
            }
            DashPattern::Custom(vals, _) => {
                let d1 = vals.first().copied().unwrap_or(4.0).max(0.5);
                let gap = vals.get(1).copied().unwrap_or(d1).max(0.5);
                let d2 = vals.get(2).copied();
                let key = format!("cd:{d1:.2}:{gap:.2}:{d2:?}");
                let name = self.common("Dash", key, |name| {
                    if let Some(l2) = d2 {
                        format!(
                            r#"<draw:stroke-dash draw:name="{name}" draw:display-name="Custom" draw:style="rect" draw:dots1="1" draw:dots1-length="{}" draw:dots2="1" draw:dots2-length="{}" draw:distance="{}"/>"#,
                            pt_str(d1),
                            pt_str(l2),
                            pt_str(gap)
                        )
                    } else {
                        format!(
                            r#"<draw:stroke-dash draw:name="{name}" draw:display-name="Custom" draw:style="rect" draw:dots1="1" draw:dots1-length="{}" draw:distance="{}"/>"#,
                            pt_str(d1),
                            pt_str(gap)
                        )
                    }
                });
                let _ = write!(s, r#" draw:stroke="dash" draw:stroke-dash="{name}""#);
            }
        }
        let w_cm = cm_in(st.width_pt / 72.0);
        let _ = write!(s, r#" svg:stroke-color="{}" svg:stroke-width="{w_cm}""#, hex_rgba(v));
        if v & 0xFF < 255 {
            let _ = write!(
                s,
                r#" svg:stroke-opacity="{}%""#,
                ((v & 0xFF) as f64 * 100.0 / 255.0).round()
            );
        }
        match st.cap {
            LineCap::Butt => {}
            LineCap::Round => s.push_str(r#" svg:stroke-linecap="round""#),
            LineCap::Square => s.push_str(r#" svg:stroke-linecap="square""#),
        }
        match st.join {
            LineJoin::Miter => {}
            LineJoin::Round => s.push_str(r#" draw:stroke-linejoin="round""#),
            LineJoin::Bevel => s.push_str(r#" draw:stroke-linejoin="bevel""#),
        }
        for (end, code, sz) in [
            ("start", st.begin_arrow, st.begin_arrow_size),
            ("end", st.end_arrow, st.end_arrow_size),
        ] {
            if code == 0 {
                continue;
            }
            let (mname, vb, d) = marker_def(code);
            let mkey = format!("m:{mname}");
            if !self.common_keys.contains_key(&mkey) {
                self.common_keys.insert(mkey, mname.to_string());
                let _ = write!(
                    self.common,
                    r#"<draw:marker draw:name="{mname}" draw:display-name="{}" svg:viewBox="{vb}" svg:d="{d}"/>"#,
                    mname.replace("_20_", " ")
                );
            }
            let scale = 0.6 + (sz.min(6) as f64) * 0.25;
            let mw_in = ((st.width_pt / 72.0) * 4.0 * scale).max(0.08);
            let _ = write!(
                s,
                r#" draw:marker-{end}="{mname}" draw:marker-{end}-width="{}""#,
                cm_in(mw_in)
            );
        }
        s
    }

    fn shadow_attrs(&self, sh: Option<Shadow>) -> String {
        let Some(sh) = sh else {
            return String::new();
        };
        let c = self.rgba(sh.color);
        let op = (sh.opacity.clamp(0.0, 1.0) * 100.0).round() as i32;
        format!(
            r#" draw:shadow="visible" draw:shadow-offset-x="{}" draw:shadow-offset-y="{}" draw:shadow-color="{}" draw:shadow-opacity="{op}%""#,
            cm_in(sh.offset_x_in),
            cm_in(-sh.offset_y_in),
            hex_rgba(c)
        )
    }

    fn emit_text(&mut self, text: &ShapeText, auto: &mut AutoStyles, out: &mut String) {
        if text.is_empty() {
            return;
        }
        // Group runs into paragraphs split on '\n'.
        let mut paras: Vec<(u32, Vec<(String, u32)>)> = Vec::new();
        let mut cur_para_ix = text.runs.first().map_or(0, |r| r.para_ix);
        let mut cur_spans: Vec<(String, u32)> = Vec::new();
        for r in &text.runs {
            let content = if let Some(fix) = r.field_ix {
                text.fields
                    .iter()
                    .find(|f| f.ix == fix)
                    .map(|f| f.cached.as_str())
                    .unwrap_or(r.text.as_str())
            } else {
                r.text.as_str()
            };
            for (li, seg) in content.split('\n').enumerate() {
                if li > 0 {
                    paras.push((cur_para_ix, std::mem::take(&mut cur_spans)));
                    cur_para_ix = r.para_ix;
                }
                if !seg.is_empty() {
                    cur_spans.push((seg.to_string(), r.char_ix));
                }
            }
        }
        paras.push((cur_para_ix, cur_spans));

        for (para_ix, spans) in paras {
            let ps = text
                .para_styles
                .iter()
                .find(|p| p.ix == para_ix)
                .cloned()
                .unwrap_or_default();
            let align = match ps.align {
                HAlign::Left => "start",
                HAlign::Center => "center",
                HAlign::Right => "end",
                HAlign::Justify => "justify",
            };
            let p_body = format!(
                r#"<style:paragraph-properties fo:text-align="{align}" fo:margin-top="{}" fo:margin-bottom="{}" fo:line-height="{}%"/>"#,
                pt_str(ps.space_before_pt),
                pt_str(ps.space_after_pt),
                (ps.line_spacing.clamp(0.5, 5.0) * 100.0).round() as i32
            );
            let p_style = auto.style("paragraph", "P", &p_body);
            let _ = write!(out, r#"<text:p text:style-name="{p_style}">"#);
            for (seg, char_ix) in spans {
                let cs = text
                    .char_styles
                    .iter()
                    .find(|c| c.ix == char_ix)
                    .cloned()
                    .unwrap_or_default();
                self.note_font(&cs.font);
                let col = self.rgba(cs.color);
                let mut tp = format!(
                    r#" style:font-name="{}" fo:font-family="'{}'" fo:font-size="{}" fo:color="{}""#,
                    esc(&cs.font),
                    esc(&cs.font),
                    pt_str(cs.size_pt),
                    hex_rgba(col)
                );
                if cs.bold {
                    tp.push_str(r#" fo:font-weight="bold""#);
                }
                if cs.italic {
                    tp.push_str(r#" fo:font-style="italic""#);
                }
                if cs.underline {
                    tp.push_str(r#" style:text-underline-style="solid" style:text-underline-type="single""#);
                }
                if cs.strike {
                    tp.push_str(r#" style:text-line-through-style="solid""#);
                }
                let t_style = auto.style("text", "T", &format!("<style:text-properties{tp}/>"));
                let _ = write!(out, r#"<text:span text:style-name="{t_style}">{}</text:span>"#, esc(&seg));
            }
            out.push_str("</text:p>");
        }
    }

    fn emit_glue_points(&self, sh: &Shape, out: &mut String) {
        // Default 4-port box needs no explicit glue points (ODF shapes already provide 0..3).
        if sh.connection_points.len() <= 4
            && sh.connection_points.iter().enumerate().all(|(i, p)| p.ix == Some(i as u32))
        {
            return;
        }
        let w = sh.xform.width.abs().max(1e-6);
        let h = sh.xform.height.abs().max(1e-6);
        for (idx, cp) in sh.connection_points.iter().enumerate() {
            if cp.del {
                continue;
            }
            let gid = cp.ix.unwrap_or(idx as u32).saturating_add(4);
            // ODF glue-point coordinates are relative to shape center (`-50%..+50%` or cm from center).
            let dx_pct = ((cp.x / w - 0.5) * 100.0).clamp(-100.0, 100.0);
            let dy_pct = (((h - cp.y) / h - 0.5) * 100.0).clamp(-100.0, 100.0);
            let dir = if cp.dir_x.abs() >= cp.dir_y.abs() {
                if cp.dir_x >= 0.0 { "right" } else { "left" }
            } else if cp.dir_y >= 0.0 {
                "up"
            } else {
                "down"
            };
            let _ = write!(
                out,
                r#"<draw:glue-point draw:id="{gid}" svg:x="{dx_pct:.2}%" svg:y="{dy_pct:.2}%" draw:escape-direction="{dir}"/>"#
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_shape(
        &mut self,
        page: &Page,
        sid: ShapeId,
        parent_xf: &Affine2D,
        inherited_layers: &[LayerId],
        inherited_master: Option<MasterId>,
        default_layer: &str,
        auto: &mut AutoStyles,
        depth: usize,
        out: &mut String,
    ) {
        if depth > MAX_GROUP_DEPTH {
            return;
        }
        let Some(sh) = page.shape(sid) else { return };
        if sh.kind == ShapeKind::Guide {
            return;
        }

        let eff_layers = if sh.layer_members.is_empty() {
            inherited_layers
        } else {
            &sh.layer_members
        };
        let layer_name = eff_layers
            .first()
            .and_then(|lid| page.layers.iter().find(|l| l.id == *lid))
            .map(|l| l.name.as_str())
            .unwrap_or(default_layer);

        let eff_master = sh.master_id.or(inherited_master);
        let m_visio = mul(parent_xf, &shape_to_parent(&sh.xform));
        let page_h = page.height_in.max(0.1);

        let link_href = sh
            .hyperlinks
            .first()
            .map(|h| h.address.as_str())
            .filter(|a| !a.is_empty());
        if let Some(href) = link_href {
            let _ = write!(out, r#"<draw:a xlink:type="simple" xlink:href="{}">"#, esc(href));
        }

        // 1. Group shape (`<draw:g>`)
        if sh.kind == ShapeKind::Group {
            let _ = write!(
                out,
                r#"<draw:g draw:id="id{}" draw:name="{}" draw:layer="{}">"#,
                sh.id,
                esc(&sh.name),
                esc(layer_name)
            );
            for &cid in &sh.children {
                self.emit_shape(
                    page,
                    cid,
                    &m_visio,
                    eff_layers,
                    eff_master,
                    default_layer,
                    auto,
                    depth + 1,
                    out,
                );
            }
            out.push_str("</draw:g>");
            if link_href.is_some() {
                out.push_str("</draw:a>");
            }
            return;
        }

        // Resolve visual style and build ODF graphic style.
        let style = resolve_style(self.doc, sh, eff_master);
        let fill_xml = self.fill_attrs(&style.fill);
        let stroke_xml = self.stroke_attrs(&style.stroke);
        let shadow_xml = self.shadow_attrs(style.shadow);
        let [ml, mt, mr, mb] = style.text_margin_in;
        let valign = match style.v_align {
            VAlign::Top => "top",
            VAlign::Middle => "middle",
            VAlign::Bottom => "bottom",
        };
        let op_xml = if style.opacity < 0.999 && !matches!(style.fill, Fill::Solid(_)) {
            format!(r#" draw:opacity="{}%""#, (style.opacity.clamp(0.0, 1.0) * 100.0).round() as i32)
        } else {
            String::new()
        };
        let g_body = format!(
            r#"<style:graphic-properties{fill_xml}{stroke_xml}{shadow_xml}{op_xml} fo:padding-left="{}" fo:padding-top="{}" fo:padding-right="{}" fo:padding-bottom="{}" draw:textarea-vertical-align="{valign}"/>"#,
            cm_in(ml),
            cm_in(mt),
            cm_in(mr),
            cm_in(mb)
        );
        let style_name = auto.style("graphic", "gr", &g_body);

        // 2. Embedded image (`ShapeKind::Foreign`)
        if let ShapeKind::Foreign { media: Some(mid) } = sh.kind {
            if let Some(href) = self.media_path(mid) {
                let pos = box_position_attrs(&m_visio, sh.xform.width, sh.xform.height, page_h);
                let _ = write!(
                    out,
                    r#"<draw:frame draw:id="id{}" draw:name="{}" draw:style-name="{style_name}" draw:layer="{}"{pos}><draw:image xlink:href="{href}" xlink:type="simple" xlink:show="embed" xlink:actuate="onLoad"/></draw:frame>"#,
                    sh.id,
                    esc(&sh.name),
                    esc(layer_name)
                );
                if link_href.is_some() {
                    out.push_str("</draw:a>");
                }
                return;
            }
        }

        // 3. 1D Connector (`<draw:connector>`)
        if sh.is_1d || sh.line_1d.is_some() {
            let line = sh.line_1d.unwrap_or_default();
            let (bx, by) = apply(parent_xf, line.begin_x, line.begin_y);
            let (ex, ey) = apply(parent_xf, line.end_x, line.end_y);
            let conn_type = if line.route_ext == 2 {
                "curve"
            } else if line.route_style == 2 || line.route_style == 16 {
                "line"
            } else {
                "standard"
            };
            let mut glue_attrs = String::new();
            for c in &page.connects {
                if c.from_sheet != sh.id {
                    continue;
                }
                if c.from_part == FROM_PART_BEGIN {
                    let _ = write!(glue_attrs, r#" draw:start-shape="id{}""#, c.to_sheet);
                    if let Some(gp) = c.connection_index() {
                        let _ = write!(glue_attrs, r#" draw:start-glue-point="{gp}""#);
                    }
                } else if c.from_part == FROM_PART_END {
                    let _ = write!(glue_attrs, r#" draw:end-shape="id{}""#, c.to_sheet);
                    if let Some(gp) = c.connection_index() {
                        let _ = write!(glue_attrs, r#" draw:end-glue-point="{gp}""#);
                    }
                }
            }
            let geoms = resolve_geoms(self.doc, sh, eff_master);
            let lowered = lower_shape_geoms(&geoms, sh.xform.width, sh.xform.height);
            let path_attrs = lowered_paths_to_odf_d(&lowered, &m_visio, page_h)
                .map(|(_, _, _, _, vb, d)| format!(r#" svg:viewBox="{vb}" svg:d="{d}""#))
                .unwrap_or_default();
            let _ = write!(
                out,
                r#"<draw:connector draw:id="id{}" draw:name="{}" draw:style-name="{style_name}" draw:layer="{}" draw:type="{conn_type}" svg:x1="{}" svg:y1="{}" svg:x2="{}" svg:y2="{}"{glue_attrs}{path_attrs}>"#,
                sh.id,
                esc(&sh.name),
                esc(layer_name),
                cm_in(bx),
                cm_in(page_h - by),
                cm_in(ex),
                cm_in(page_h - ey)
            );
            self.emit_text(&sh.text, auto, out);
            out.push_str("</draw:connector>");
            if link_href.is_some() {
                out.push_str("</draw:a>");
            }
            return;
        }

        let geoms = resolve_geoms(self.doc, sh, eff_master);

        // 4. Pure text box (no fill, no stroke, non-empty text)
        let no_fill = matches!(style.fill, Fill::None);
        let no_stroke = style.stroke.color.is_none() || style.stroke.width_pt <= 0.0;
        if no_fill && no_stroke && !sh.text.is_empty() {
            let pos = box_position_attrs(&m_visio, sh.xform.width, sh.xform.height, page_h);
            let _ = write!(
                out,
                r#"<draw:frame draw:id="id{}" draw:name="{}" draw:style-name="{style_name}" draw:layer="{}"{pos}><draw:text-box>"#,
                sh.id,
                esc(&sh.name),
                esc(layer_name)
            );
            self.emit_text(&sh.text, auto, out);
            out.push_str("</draw:text-box></draw:frame>");
            if link_href.is_some() {
                out.push_str("</draw:a>");
            }
            return;
        }

        // 5. Simple rectangle / rounded rectangle
        if is_unit_rect_geom(&geoms) {
            let pos = box_position_attrs(&m_visio, sh.xform.width, sh.xform.height, page_h);
            let corner = if style.stroke.rounding_in > 1e-6 {
                format!(r#" draw:corner-radius="{}""#, cm_in(style.stroke.rounding_in))
            } else {
                String::new()
            };
            let _ = write!(
                out,
                r#"<draw:rect draw:id="id{}" draw:name="{}" draw:style-name="{style_name}" draw:layer="{}"{pos}{corner}>"#,
                sh.id,
                esc(&sh.name),
                esc(layer_name)
            );
            self.emit_glue_points(sh, out);
            self.emit_text(&sh.text, auto, out);
            out.push_str("</draw:rect>");
            if link_href.is_some() {
                out.push_str("</draw:a>");
            }
            return;
        }

        // 6. Simple ellipse / circle
        if is_unit_ellipse_geom(&geoms) {
            let pos = box_position_attrs(&m_visio, sh.xform.width, sh.xform.height, page_h);
            let _ = write!(
                out,
                r#"<draw:ellipse draw:id="id{}" draw:name="{}" draw:style-name="{style_name}" draw:layer="{}"{pos}>"#,
                sh.id,
                esc(&sh.name),
                esc(layer_name)
            );
            self.emit_glue_points(sh, out);
            self.emit_text(&sh.text, auto, out);
            out.push_str("</draw:ellipse>");
            if link_href.is_some() {
                out.push_str("</draw:a>");
            }
            return;
        }

        // 7. OOXML Preset (`<draw:custom-shape>`)
        if let Some((preset_name, adj)) = single_preset_geom(&geoms) {
            let pos = box_position_attrs(&m_visio, sh.xform.width, sh.xform.height, page_h);
            let odf_ty = odf_custom_type(preset_name);
            let mods = if !adj.is_empty() {
                let s = adj
                    .iter()
                    .map(|(_, v)| v.to_string())
                    .collect::<Vec<_>>()
                    .join(" ");
                format!(r#" draw:modifiers="{s}""#)
            } else {
                String::new()
            };
            let lowered = lower_shape_geoms(&geoms, sh.xform.width, sh.xform.height);
            let ep = local_paths_to_enhanced_path(&lowered, sh.xform.width, sh.xform.height);
            let _ = write!(
                out,
                r#"<draw:custom-shape draw:id="id{}" draw:name="{}" draw:style-name="{style_name}" draw:layer="{}"{pos}>"#,
                sh.id,
                esc(&sh.name),
                esc(layer_name)
            );
            self.emit_glue_points(sh, out);
            self.emit_text(&sh.text, auto, out);
            let _ = write!(
                out,
                r#"<draw:enhanced-geometry svg:viewBox="0 0 21600 21600" draw:type="{}"{mods} draw:enhanced-path="{}"/></draw:custom-shape>"#,
                esc(&odf_ty),
                ep
            );
            if link_href.is_some() {
                out.push_str("</draw:a>");
            }
            return;
        }

        // 8. General vector path (`<draw:path>`)
        let lowered = lower_shape_geoms(&geoms, sh.xform.width, sh.xform.height);
        if let Some((x_in, y_top_in, w_in, h_in, vb, d)) = lowered_paths_to_odf_d(&lowered, &m_visio, page_h) {
            let _ = write!(
                out,
                r#"<draw:path draw:id="id{}" draw:name="{}" draw:style-name="{style_name}" draw:layer="{}" svg:x="{}" svg:y="{}" svg:width="{}" svg:height="{}" svg:viewBox="{vb}" svg:d="{d}">"#,
                sh.id,
                esc(&sh.name),
                esc(layer_name),
                cm_in(x_in),
                cm_in(y_top_in),
                cm_in(w_in),
                cm_in(h_in)
            );
            self.emit_glue_points(sh, out);
            self.emit_text(&sh.text, auto, out);
            out.push_str("</draw:path>");
        } else {
            let pos = box_position_attrs(&m_visio, sh.xform.width, sh.xform.height, page_h);
            let _ = write!(
                out,
                r#"<draw:rect draw:id="id{}" draw:name="{}" draw:style-name="{style_name}" draw:layer="{}"{pos}>"#,
                sh.id,
                esc(&sh.name),
                esc(layer_name)
            );
            self.emit_text(&sh.text, auto, out);
            out.push_str("</draw:rect>");
        }
        if link_href.is_some() {
            out.push_str("</draw:a>");
        }
    }
}

fn box_position_attrs(m_visio: &Affine2D, w_in: f64, h_in: f64, page_h_in: f64) -> String {
    let w = w_in.abs().max(0.0);
    let h = h_in.abs().max(0.0);
    // Extract composed center and CCW rotation angle from `m_visio`.
    let (cx_v, cy_v) = apply(m_visio, w_in * 0.5, h_in * 0.5);
    let cx_odf = cx_v;
    let cy_odf = page_h_in - cy_v;
    let angle = m_visio[1].atan2(m_visio[0]);
    let size = format!(r#" svg:width="{}" svg:height="{}""#, cm_in(w), cm_in(h));
    if angle.abs() < 1e-6 || (angle.abs() - std::f64::consts::TAU).abs() < 1e-6 {
        let x = cx_odf - w * 0.5;
        let y = cy_odf - h * 0.5;
        format!(r#"{size} svg:x="{}" svg:y="{}""#, cm_in(x), cm_in(y))
    } else {
        // ODF rotates CCW by `angle` about top-left (0,0), then translates to (tx, ty).
        let (sa, ca) = angle.sin_cos();
        let rx = (w * 0.5) * ca + (h * 0.5) * sa;
        let ry = -(w * 0.5) * sa + (h * 0.5) * ca;
        let tx = cx_odf - rx;
        let ty = cy_odf - ry;
        format!(
            r#"{size} draw:transform="rotate ({angle:.6}) translate ({} {})""#,
            cm_in(tx),
            cm_in(ty)
        )
    }
}

fn is_unit_rect_geom(geoms: &[GeomSection]) -> bool {
    let vis: Vec<&GeomSection> = geoms.iter().filter(|g| !g.del && !g.no_show).collect();
    if vis.len() != 1 || vis[0].rows.len() != 5 {
        return false;
    }
    matches!(
        vis[0].rows.as_slice(),
        [
            GeomRow::RelMoveTo { x: x0, y: y0 },
            GeomRow::RelLineTo { x: x1, y: y1 },
            GeomRow::RelLineTo { x: x2, y: y2 },
            GeomRow::RelLineTo { x: x3, y: y3 },
            GeomRow::RelLineTo { x: x4, y: y4 },
        ] if x0.abs() < 1e-6
            && y0.abs() < 1e-6
            && (*x1 - 1.0).abs() < 1e-6
            && y1.abs() < 1e-6
            && (*x2 - 1.0).abs() < 1e-6
            && (*y2 - 1.0).abs() < 1e-6
            && x3.abs() < 1e-6
            && (*y3 - 1.0).abs() < 1e-6
            && x4.abs() < 1e-6
            && y4.abs() < 1e-6
    )
}

fn is_unit_ellipse_geom(geoms: &[GeomSection]) -> bool {
    let vis: Vec<&GeomSection> = geoms.iter().filter(|g| !g.del && !g.no_show).collect();
    vis.len() == 1 && vis[0].rows.len() == 1 && matches!(vis[0].rows[0], GeomRow::Ellipse { .. })
}

fn single_preset_geom(geoms: &[GeomSection]) -> Option<(&str, &[(String, i64)])> {
    let vis: Vec<&GeomSection> = geoms.iter().filter(|g| !g.del && !g.no_show).collect();
    if vis.len() == 1 && vis[0].rows.len() == 1 {
        if let GeomRow::Preset { name, adj } = &vis[0].rows[0] {
            return Some((name.as_str(), adj.as_slice()));
        }
    }
    None
}

fn odf_custom_type(preset: &str) -> String {
    match preset {
        "rect" => "rectangle".into(),
        "roundRect" => "round-rectangle".into(),
        "ellipse" => "ellipse".into(),
        "diamond" => "diamond".into(),
        "triangle" => "isosceles-triangle".into(),
        "rtTriangle" => "right-triangle".into(),
        "parallelogram" => "parallelogram".into(),
        "trapezoid" => "trapezoid".into(),
        "pentagon" => "pentagon".into(),
        "hexagon" => "hexagon".into(),
        "octagon" => "octagon".into(),
        "cloud" => "cloud".into(),
        "flowChartProcess" => "flowchart-process".into(),
        "flowChartDecision" => "flowchart-decision".into(),
        "flowChartTerminator" => "flowchart-terminator".into(),
        "flowChartInputOutput" => "flowchart-data".into(),
        "flowChartDocument" => "flowchart-document".into(),
        other => format!(
            "ooxml-{}",
            other
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .collect::<String>()
        ),
    }
}

fn local_paths_to_enhanced_path(
    paths: &[officina_diagram::geom::VecPath],
    w: f64,
    h: f64,
) -> String {
    let sw = if w.abs() > 1e-6 { 21_600.0 / w } else { 1.0 };
    let sh = if h.abs() > 1e-6 { 21_600.0 / h } else { 1.0 };
    let mut d = String::new();
    for vp in paths {
        for &st in &vp.steps {
            let map = |x: f64, y: f64| -> (i64, i64) {
                ((x * sw).round() as i64, ((h - y) * sh).round() as i64)
            };
            match st {
                PathStep::MoveTo(x, y) => {
                    let (a, b) = map(x, y);
                    let _ = write!(d, "M {a} {b} ");
                }
                PathStep::LineTo(x, y) => {
                    let (a, b) = map(x, y);
                    let _ = write!(d, "L {a} {b} ");
                }
                PathStep::CubicTo(x1, y1, x2, y2, x3, y3) => {
                    let (a, b) = map(x1, y1);
                    let (c, e) = map(x2, y2);
                    let (f, g) = map(x3, y3);
                    let _ = write!(d, "C {a} {b} {c} {e} {f} {g} ");
                }
                PathStep::Close => d.push_str("Z "),
            }
        }
        d.push_str("N ");
    }
    d.trim_end().to_string()
}

/// Converts lowered shape paths (Visio local inches) into ODF top-left page-space
/// bounding box (inches) plus integer `svg:viewBox` and `svg:d`.
fn lowered_paths_to_odf_d(
    paths: &[officina_diagram::geom::VecPath],
    m_visio: &Affine2D,
    page_h_in: f64,
) -> Option<(f64, f64, f64, f64, String, String)> {
    // Map Visio bottom-left inches -> ODF top-left inches.
    let to_odf = [1.0, 0.0, 0.0, -1.0, 0.0, page_h_in];
    let xf = mul(&to_odf, m_visio);

    let mut x0 = f64::INFINITY;
    let mut y0 = f64::INFINITY;
    let mut x1 = f64::NEG_INFINITY;
    let mut y1 = f64::NEG_INFINITY;
    let mut mapped: Vec<Vec<PathStep>> = Vec::with_capacity(paths.len());

    let mut add_pt = |x: f64, y: f64| -> (f64, f64) {
        let (nx, ny) = apply(&xf, x, y);
        if nx.is_finite() && ny.is_finite() {
            x0 = x0.min(nx);
            y0 = y0.min(ny);
            x1 = x1.max(nx);
            y1 = y1.max(ny);
            (nx, ny)
        } else {
            (0.0, 0.0)
        }
    };

    for vp in paths {
        let mut steps = Vec::with_capacity(vp.steps.len());
        for &st in &vp.steps {
            steps.push(match st {
                PathStep::MoveTo(x, y) => {
                    let (a, b) = add_pt(x, y);
                    PathStep::MoveTo(a, b)
                }
                PathStep::LineTo(x, y) => {
                    let (a, b) = add_pt(x, y);
                    PathStep::LineTo(a, b)
                }
                PathStep::CubicTo(a, b, c, d, e, f) => {
                    let p1 = add_pt(a, b);
                    let p2 = add_pt(c, d);
                    let p3 = add_pt(e, f);
                    PathStep::CubicTo(p1.0, p1.1, p2.0, p2.1, p3.0, p3.1)
                }
                PathStep::Close => PathStep::Close,
            });
        }
        if !steps.is_empty() {
            mapped.push(steps);
        }
    }
    if mapped.is_empty() || !x0.is_finite() || !y0.is_finite() {
        return None;
    }
    let w_in = (x1 - x0).max(1e-4);
    let h_in = (y1 - y0).max(1e-4);
    // Use 1/1000 inch integer grid in viewBox for crisp precision.
    let scale = 1000.0;
    let vw = (w_in * scale).round().max(1.0) as i64;
    let vh = (h_in * scale).round().max(1.0) as i64;
    let qx = |x: f64| ((x - x0) * scale).round() as i64;
    let qy = |y: f64| ((y - y0) * scale).round() as i64;

    let mut d = String::new();
    for steps in &mapped {
        for &st in steps {
            match st {
                PathStep::MoveTo(x, y) => {
                    let _ = write!(d, "M{} {} ", qx(x), qy(y));
                }
                PathStep::LineTo(x, y) => {
                    let _ = write!(d, "L{} {} ", qx(x), qy(y));
                }
                PathStep::CubicTo(a, b, c, e, f, g) => {
                    let _ = write!(d, "C{} {} {} {} {} {} ", qx(a), qy(b), qx(c), qy(e), qx(f), qy(g));
                }
                PathStep::Close => d.push_str("Z "),
            }
        }
    }
    Some((x0, y0, w_in, h_in, format!("0 0 {vw} {vh}"), d.trim_end().to_string()))
}

fn marker_def(code: u8) -> (&'static str, &'static str, &'static str) {
    match code {
        1 | 2 | 3 => ("Line_20_Arrow", "0 0 20 30", "M10 0 L20 28 L17 30 L10 8 L3 30 L0 28 Z"),
        5 => ("Arrow_20_concave", "0 0 20 30", "M10 0 L20 30 L10 22 L0 30 Z"),
        10 | 20 => ("Circle", "0 0 20 20", "M20 10 C20 15.5 15.5 20 10 20 C4.5 20 0 15.5 0 10 C0 4.5 4.5 0 10 0 C15.5 0 20 4.5 20 10 Z"),
        11 | 22 => ("Diamond", "0 0 20 20", "M10 0 L20 10 L10 20 L0 10 Z"),
        _ => ("Arrow", "0 0 20 30", "M10 0 L20 30 L0 30 Z"),
    }
}

/// Serializes `doc` into an ODF 1.3 Drawing (`.odg`) ZIP package written to `out`.
pub fn write<O: Write>(doc: &Diagram, out: O) -> io::Result<O> {
    let mut w = OdgWriter::new(doc);

    // Collect page layouts (deduplicated by rounded width/height) and layers.
    let mut page_layouts = String::new();
    let mut layout_keys: HashMap<(i64, i64), String> = HashMap::new();
    let mut layout_for_page: HashMap<PageId, String> = HashMap::new();
    let mut all_layers: Vec<&Layer> = Vec::new();
    let mut seen_layers: HashSet<String> = HashSet::new();

    for p in &doc.pages {
        let wk = (p.width_in.max(0.1) * 1000.0).round() as i64;
        let hk = (p.height_in.max(0.1) * 1000.0).round() as i64;
        let lname = if let Some(existing) = layout_keys.get(&(wk, hk)) {
            existing.clone()
        } else {
            let n = format!("PM{}", layout_keys.len() + 1);
            let orient = if p.width_in >= p.height_in {
                "landscape"
            } else {
                "portrait"
            };
            let _ = write!(
                page_layouts,
                r#"<style:page-layout style:name="{n}"><style:page-layout-properties fo:margin-top="0cm" fo:margin-bottom="0cm" fo:margin-left="0cm" fo:margin-right="0cm" fo:page-width="{}" fo:page-height="{}" style:print-orientation="{orient}"/></style:page-layout>"#,
                cm_in(p.width_in.max(0.1)),
                cm_in(p.height_in.max(0.1))
            );
            layout_keys.insert((wk, hk), n.clone());
            n
        };
        layout_for_page.insert(p.id, lname);

        for l in &p.layers {
            if !l.name.is_empty() && seen_layers.insert(l.name.clone()) {
                all_layers.push(l);
            }
        }
    }
    if page_layouts.is_empty() {
        page_layouts.push_str(
            r#"<style:page-layout style:name="PM1"><style:page-layout-properties fo:margin-top="0cm" fo:margin-bottom="0cm" fo:margin-left="0cm" fo:margin-right="0cm" fo:page-width="27.94cm" fo:page-height="21.59cm" style:print-orientation="landscape"/></style:page-layout>"#,
        );
    }

    // Build `<draw:layer-set>`.
    let mut layer_set = String::from("<draw:layer-set>");
    for std_layer in ["layout", "background", "backgroundobjects", "controls", "measurelines"] {
        let _ = write!(layer_set, r#"<draw:layer draw:name="{std_layer}"/>"#);
    }
    for l in &all_layers {
        if matches!(
            l.name.as_str(),
            "layout" | "background" | "backgroundobjects" | "controls" | "measurelines"
        ) {
            continue;
        }
        let disp = match (l.visible, l.print) {
            (true, true) => "always",
            (true, false) => "screen",
            (false, true) => "printer",
            (false, false) => "none",
        };
        let prot = if l.lock { "true" } else { "false" };
        let _ = write!(
            layer_set,
            r#"<draw:layer draw:name="{}" draw:protected="{prot}" draw:display="{disp}"/>"#,
            esc(&l.name)
        );
    }
    layer_set.push_str("</draw:layer-set>");

    // Build `<style:master-page>` entries (Default + each background page).
    let mut master_auto = AutoStyles::new("M");
    let mut masters_xml = String::new();
    let default_pm = doc
        .pages
        .first()
        .and_then(|p| layout_for_page.get(&p.id))
        .map(String::as_str)
        .unwrap_or("PM1");
    let _ = write!(
        masters_xml,
        r#"<style:master-page style:name="Default" style:page-layout-name="{default_pm}"/>"#
    );

    let mut bg_master_names: HashMap<PageId, String> = HashMap::new();
    let has_fg = doc.pages.iter().any(|p| !p.is_background);
    if has_fg {
        for p in doc.pages.iter().filter(|p| p.is_background) {
            let mname = format!("BG_{}", p.id);
            let pm = layout_for_page
                .get(&p.id)
                .map(String::as_str)
                .unwrap_or("PM1");
            let _ = write!(
                masters_xml,
                r#"<style:master-page style:name="{mname}" style:display-name="{}" style:page-layout-name="{pm}">"#,
                esc(&p.name)
            );
            for &sid in &p.top_level {
                w.emit_shape(
                    p,
                    sid,
                    &IDENTITY,
                    &[],
                    None,
                    "backgroundobjects",
                    &mut master_auto,
                    0,
                    &mut masters_xml,
                );
            }
            masters_xml.push_str("</style:master-page>");
            bg_master_names.insert(p.id, mname);
        }
    }

    // Build foreground `<draw:page>` entries in `content.xml`.
    let mut content_auto = AutoStyles::new("");
    let mut pages_xml = String::new();
    let fg_pages: Vec<&Page> = if has_fg {
        doc.pages.iter().filter(|p| !p.is_background).collect()
    } else {
        doc.pages.iter().collect()
    };

    for (idx, p) in fg_pages.iter().enumerate() {
        let pm = layout_for_page
            .get(&p.id)
            .map(String::as_str)
            .unwrap_or("PM1");
        let mp_name = p
            .back_page
            .and_then(|bid| bg_master_names.get(&bid).cloned())
            .unwrap_or_else(|| {
                if pm == default_pm {
                    "Default".into()
                } else {
                    let custom_mp = format!("MP_{}", p.id);
                    let _ = write!(
                        masters_xml,
                        r#"<style:master-page style:name="{custom_mp}" style:page-layout-name="{pm}"/>"#
                    );
                    custom_mp
                }
            });
        let dp_style = content_auto.style(
            "drawing-page",
            "dp",
            r#"<style:drawing-page-properties draw:background-size="border" draw:fill="none"/>"#,
        );
        let pname = if p.name.is_empty() {
            format!("page{}", idx + 1)
        } else {
            p.name.clone()
        };
        let _ = write!(
            pages_xml,
            r#"<draw:page draw:name="{}" draw:style-name="{dp_style}" draw:master-page-name="{mp_name}">"#,
            esc(&pname)
        );
        for &sid in &p.top_level {
            w.emit_shape(
                p,
                sid,
                &IDENTITY,
                &[],
                None,
                "layout",
                &mut content_auto,
                0,
                &mut pages_xml,
            );
        }
        pages_xml.push_str("</draw:page>");
    }

    let fonts_xml: String = w
        .fonts
        .iter()
        .map(|f| format!(r#"<style:font-face style:name="{0}" svg:font-family="'{0}'"/>"#, esc(f)))
        .collect();

    let content_xml = format!(
        r#"{HEAD}<office:document-content {NS}><office:font-face-decls>{fonts_xml}</office:font-face-decls><office:automatic-styles>{}</office:automatic-styles><office:body><office:drawing>{pages_xml}</office:drawing></office:body></office:document-content>"#,
        content_auto.xml
    );
    let styles_xml = format!(
        r#"{HEAD}<office:document-styles {NS}><office:font-face-decls>{fonts_xml}</office:font-face-decls><office:styles><style:default-style style:family="graphic"><style:graphic-properties draw:shadow="hidden"/><style:text-properties fo:font-size="10pt"/></style:default-style>{}</office:styles><office:automatic-styles>{page_layouts}{}</office:automatic-styles><office:master-styles>{layer_set}{masters_xml}</office:master-styles></office:document-styles>"#,
        w.common, master_auto.xml
    );
    let meta_xml = format!(
        r#"{HEAD}<office:document-meta {NS}><office:meta><dc:title>{}</dc:title><meta:generator>Atrium Officina</meta:generator></office:meta></office:document-meta>"#,
        esc(&doc.title)
    );

    let mut manifest = format!(
        r#"{HEAD}<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" manifest:version="1.3"><manifest:file-entry manifest:full-path="/" manifest:version="1.3" manifest:media-type="{MIME_ODG}"/><manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/><manifest:file-entry manifest:full-path="styles.xml" manifest:media-type="text/xml"/><manifest:file-entry manifest:full-path="meta.xml" manifest:media-type="text/xml"/>"#
    );
    for (name, _, mime) in &w.files {
        let _ = write!(
            manifest,
            r#"<manifest:file-entry manifest:full-path="{}" manifest:media-type="{}"/>"#,
            esc(name),
            esc(mime)
        );
    }
    manifest.push_str("</manifest:manifest>");

    let mut z = ZipWriter::new(out);
    // ODF 1.3 §3.3: `mimetype` MUST be the first entry, stored uncompressed.
    z.add_stored("mimetype", MIME_ODG.as_bytes())?;
    z.add("content.xml", content_xml.as_bytes())?;
    z.add("styles.xml", styles_xml.as_bytes())?;
    z.add("meta.xml", meta_xml.as_bytes())?;
    z.add("META-INF/manifest.xml", manifest.as_bytes())?;
    for (name, bytes, _) in &w.files {
        z.add_stored(name, bytes)?;
    }
    z.finish()
}
