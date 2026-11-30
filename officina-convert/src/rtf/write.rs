//! `.rtf` writer over our validated [`TextDoc`] model.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io;

use officina_text::model::{Align, LineSpacing, Para, TextDoc, VertAlign, OBJECT_CHAR};

/// Writes `doc` as Rich Text Format (`.rtf`).
pub fn write<W: io::Write>(doc: &TextDoc, mut out: W) -> io::Result<W> {
    let mut fonts: Vec<String> = vec!["IBM Plex Sans".to_string()];
    let mut font_id: HashMap<String, usize> = HashMap::from([("IBM Plex Sans".to_string(), 0)]);
    let mut colors: Vec<u32> = Vec::new();
    let mut color_id: HashMap<u32, usize> = HashMap::new();

    let mut reg_font = |name: &str| -> usize {
        if let Some(&id) = font_id.get(name) {
            return id;
        }
        let id = fonts.len();
        fonts.push(name.to_string());
        font_id.insert(name.to_string(), id);
        id
    };
    let mut reg_color = |rgb: u32| -> usize {
        let c = rgb & 0xFF_FFFF;
        if let Some(&id) = color_id.get(&c) {
            return id;
        }
        let id = colors.len() + 1;
        colors.push(c);
        color_id.insert(c, id);
        id
    };

    // Pre-collect fonts and colors used across body paragraphs.
    for blk in doc.blocks.iter() {
        let Some(p) = blk.as_para() else { continue };
        let (_, cf) = doc.styles.para_format(p.style, &p.props);
        reg_font(&cf.family);
        if cf.color != 0 {
            reg_color(cf.color);
        }
        for (_, _, a) in p.spans() {
            let r = doc.styles.char_format(&cf, doc.attrs.get(a));
            reg_font(&r.family);
            if r.color != 0 {
                reg_color(r.color);
            }
            if let Some(h) = r.highlight {
                reg_color(h);
            }
        }
    }

    let mut rtf = String::from("{\\rtf1\\ansi\\deff0\n");
    rtf.push_str("{\\fonttbl");
    for (i, f) in fonts.iter().enumerate() {
        let _ = write!(rtf, "{{\\f{i}\\fnil {};}}", rtf_escape(f));
    }
    rtf.push_str("}\n");

    rtf.push_str("{\\colortbl;");
    for c in &colors {
        let _ = write!(rtf, "\\red{}\\green{}\\blue{};", (c >> 16) & 0xFF, (c >> 8) & 0xFF, c & 0xFF);
    }
    rtf.push_str("}\n");

    if !doc.props.is_empty() {
        rtf.push_str("{\\info");
        if !doc.props.title.is_empty() {
            let _ = write!(rtf, "{{\\title {}}}", rtf_escape(&doc.props.title));
        }
        if !doc.props.subject.is_empty() {
            let _ = write!(rtf, "{{\\subject {}}}", rtf_escape(&doc.props.subject));
        }
        if !doc.props.author.is_empty() {
            let _ = write!(rtf, "{{\\author {}}}", rtf_escape(&doc.props.author));
        }
        if !doc.props.keywords.is_empty() {
            let _ = write!(rtf, "{{\\keywords {}}}", rtf_escape(&doc.props.keywords));
        }
        if !doc.props.category.is_empty() {
            let _ = write!(rtf, "{{\\category {}}}", rtf_escape(&doc.props.category));
        }
        if !doc.props.comments.is_empty() {
            let _ = write!(rtf, "{{\\doccomm {}}}", rtf_escape(&doc.props.comments));
        }
        rtf.push_str("}\n");
    }

    let g = &doc.page;
    let _ = writeln!(
        rtf,
        "\\paperw{}\\paperh{}\\margl{}\\margr{}\\margt{}\\margb{}",
        g.width, g.height, g.margin_start, g.margin_end, g.margin_top, g.margin_bottom
    );
    if let Some(h) = &doc.header {
        let _ = writeln!(rtf, "{{\\header \\pard {} \\par}}", rtf_escape(&h.text));
    }
    if let Some(f) = &doc.footer {
        let _ = writeln!(rtf, "{{\\footer \\pard {} \\par}}", rtf_escape(&f.text));
    }

    let n = doc.blocks.len();
    for bi in 0..n {
        let Some(p) = doc.para(bi) else { continue };
        write_para(doc, p, bi + 1 == n, &font_id, &color_id, &mut rtf);
    }
    rtf.push('}');
    out.write_all(rtf.as_bytes())?;
    Ok(out)
}

fn write_para(
    doc: &TextDoc,
    p: &Para,
    last: bool,
    font_id: &HashMap<String, usize>,
    color_id: &HashMap<u32, usize>,
    out: &mut String,
) {
    let (pf, cf) = doc.styles.para_format(p.style, &p.props);
    if pf.page_break_before {
        out.push_str("\\page ");
    }
    out.push_str("\\pard");
    match pf.align {
        Align::Start => out.push_str("\\ql"),
        Align::Center => out.push_str("\\qc"),
        Align::End => out.push_str("\\qr"),
        Align::Justify => out.push_str("\\qj"),
    }
    if pf.indent_start != 0 {
        let _ = write!(out, "\\li{}", pf.indent_start);
    }
    if pf.indent_end != 0 {
        let _ = write!(out, "\\ri{}", pf.indent_end);
    }
    if pf.first_line != 0 {
        let _ = write!(out, "\\fi{}", pf.first_line);
    }
    if pf.space_before != 0 {
        let _ = write!(out, "\\sb{}", pf.space_before);
    }
    if pf.space_after != 0 {
        let _ = write!(out, "\\sa{}", pf.space_after);
    }
    match pf.line_spacing {
        LineSpacing::Multiple(pct) if pct != 100 => {
            let _ = write!(out, "\\sl{}\\slmult1", (pct as i64) * 240 / 100);
        }
        LineSpacing::Exact(t) => {
            let _ = write!(out, "\\sl-{t}\\slmult0");
        }
        LineSpacing::AtLeast(t) => {
            let _ = write!(out, "\\sl{t}\\slmult0");
        }
        _ => {}
    }
    if let Some(lvl) = pf.outline_level.filter(|&l| (1..=9).contains(&l)) {
        let _ = write!(out, "\\outlinelevel{}", lvl - 1);
    }
    out.push(' ');

    for (s, e, a) in p.spans() {
        if s >= e {
            continue;
        }
        let attrs = doc.attrs.get(a);
        if attrs.deleted.is_some() || attrs.conflict.is_some() {
            continue;
        }
        let r = doc.styles.char_format(&cf, attrs);
        out.push('{');
        if let Some(&fid) = font_id.get(r.family.as_ref()) {
            let _ = write!(out, "\\f{fid}");
        }
        let _ = write!(out, "\\fs{}", r.size);
        if r.bold {
            out.push_str("\\b");
        }
        if r.italic {
            out.push_str("\\i");
        }
        if r.underline {
            out.push_str("\\ul");
        }
        if r.strike {
            out.push_str("\\strike");
        }
        if r.hidden {
            out.push_str("\\v");
        }
        match r.vert {
            VertAlign::Super => out.push_str("\\super"),
            VertAlign::Sub => out.push_str("\\sub"),
            VertAlign::Baseline => {}
        }
        if r.color != 0 {
            if let Some(&cid) = color_id.get(&r.color) {
                let _ = write!(out, "\\cf{cid}");
            }
        }
        if let Some(h) = r.highlight {
            if let Some(&hid) = color_id.get(&h) {
                let _ = write!(out, "\\highlight{hid}");
            }
        }
        out.push(' ');

        let piece = &p.text[s as usize..e as usize];
        let body = if let Some(mf) = &attrs.merge_field {
            format!(
                "{{\\field{{\\*\\fldinst{{MERGEFIELD \"{}\"}}}}{{\\fldrslt {}}}}}",
                rtf_escape(mf),
                rtf_escape(&doc.merge_field_text(mf))
            )
        } else if let Some(url) = &r.link {
            format!(
                "{{\\field{{\\*\\fldinst{{HYPERLINK \"{}\"}}}}{{\\fldrslt {}}}}}",
                rtf_escape(url),
                rtf_escape(piece)
            )
        } else {
            rtf_escape(piece)
        };
        out.push_str(&body);
        out.push('}');
    }
    if !last {
        out.push_str("\\par\n");
    } else {
        out.push('\n');
    }
}

fn rtf_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '{' => out.push_str("\\{"),
            '}' => out.push_str("\\}"),
            '\t' => out.push_str("\\tab "),
            '\u{2028}' | '\n' => out.push_str("\\line "),
            OBJECT_CHAR => {}
            c if c.is_ascii() => out.push(c),
            c => {
                let mut buf = [0u16; 2];
                for u in c.encode_utf16(&mut buf) {
                    let signed = *u as i16;
                    let _ = write!(out, "\\u{signed}?");
                }
            }
        }
    }
    out
}
