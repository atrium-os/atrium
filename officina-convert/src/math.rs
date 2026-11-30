//! OMML (`.docx`) and ODF MathML (`.odt`) equation codecs
//! (docs/spec/officina.md §16.169, §16.174).
//!
//! Writers compile without the `read` feature (used by `atrium-write` via
//! `default-features = false`). Readers validate strict depth (`<= 64`), node
//! count, matrix dimensions, and text bounds before constructing an `Equation`.

use std::fmt::Write as _;
use std::sync::Arc;

use officina_text::math::{
    classify_run, is_nary_op, simplify_row, AccentKind, EqParseError, Equation, MathNode,
    MathRunKind, MAX_EQUATION_DEPTH, MAX_EQUATION_NODES, MAX_MATH_GROUP_ITEMS, MAX_MATH_TEXT,
    MAX_MATRIX_COLS, MAX_MATRIX_ROWS,
};

use crate::xml::esc;

#[cfg(feature = "read")]
use crate::xml::{El, Node};

// ---------- OMML (WordprocessingML Math) Reader ----------

#[cfg(feature = "read")]
fn local(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

#[cfg(feature = "read")]
fn omml_val<'a>(el: &'a El, attr: &str) -> Option<&'a str> {
    el.attr(attr).or_else(|| el.attr(local(attr)))
}

#[cfg(feature = "read")]
fn omml_hide(pr: Option<&El>, tag: &str) -> bool {
    let Some(child) = pr.and_then(|p| p.els().find(|e| local(&e.name) == tag)) else {
        return false;
    };
    match omml_val(child, "m:val") {
        None => true,
        Some(v) => matches!(v, "1" | "true" | "on"),
    }
}

#[cfg(feature = "read")]
struct OmmlReader {
    nodes: usize,
}

#[cfg(feature = "read")]
impl OmmlReader {
    fn bump(&mut self) -> Result<(), EqParseError> {
        self.nodes += 1;
        if self.nodes > MAX_EQUATION_NODES {
            return Err(EqParseError::TooManyNodes);
        }
        Ok(())
    }

    fn read_container(&mut self, el: &El, depth: usize) -> Result<MathNode, EqParseError> {
        if depth > MAX_EQUATION_DEPTH {
            return Err(EqParseError::TooDeep);
        }
        let mut items = Vec::new();
        for child in el.els() {
            let tag = local(&child.name);
            if tag.ends_with("Pr") {
                continue;
            }
            if items.len() >= MAX_MATH_GROUP_ITEMS {
                return Err(EqParseError::TooManyItems);
            }
            items.push(self.read_el(child, depth + 1)?);
        }
        self.bump()?;
        Ok(simplify_row(items))
    }

    fn read_child(&mut self, parent: &El, tag: &str, depth: usize) -> Result<Option<MathNode>, EqParseError> {
        match parent.els().find(|e| local(&e.name) == tag) {
            Some(c) => Ok(Some(self.read_container(c, depth)?)),
            None => Ok(None),
        }
    }

    fn read_el(&mut self, el: &El, depth: usize) -> Result<MathNode, EqParseError> {
        if depth > MAX_EQUATION_DEPTH {
            return Err(EqParseError::TooDeep);
        }
        self.bump()?;
        match local(&el.name) {
            "oMath" | "e" | "num" | "den" | "sup" | "sub" | "deg" | "lim" | "fName" | "groupChr" | "box" | "borderBox" | "phant" => {
                if let Some(inner) = el.els().find(|e| local(&e.name) == "e") {
                    if matches!(local(&el.name), "groupChr" | "box" | "borderBox" | "phant") {
                        return self.read_container(inner, depth + 1);
                    }
                }
                self.read_container(el, depth)
            }
            "f" => {
                let pr = el.els().find(|e| local(&e.name) == "fPr");
                let bar = pr
                    .and_then(|p| p.els().find(|e| local(&e.name) == "type"))
                    .and_then(|t| omml_val(t, "m:val"))
                    != Some("noBar");
                let num = self.read_child(el, "num", depth + 1)?.unwrap_or(MathNode::Empty);
                let den = self.read_child(el, "den", depth + 1)?.unwrap_or(MathNode::Empty);
                Ok(MathNode::Frac { num: Box::new(num), den: Box::new(den), bar })
            }
            "sSup" => {
                let base = self.read_child(el, "e", depth + 1)?.unwrap_or(MathNode::Empty);
                let sup = self.read_child(el, "sup", depth + 1)?.unwrap_or(MathNode::Empty);
                Ok(MathNode::Sup { base: Box::new(base), sup: Box::new(sup) })
            }
            "sSub" => {
                let base = self.read_child(el, "e", depth + 1)?.unwrap_or(MathNode::Empty);
                let sub = self.read_child(el, "sub", depth + 1)?.unwrap_or(MathNode::Empty);
                Ok(MathNode::Sub { base: Box::new(base), sub: Box::new(sub) })
            }
            "sSubSup" => {
                let base = self.read_child(el, "e", depth + 1)?.unwrap_or(MathNode::Empty);
                let sub = self.read_child(el, "sub", depth + 1)?.unwrap_or(MathNode::Empty);
                let sup = self.read_child(el, "sup", depth + 1)?.unwrap_or(MathNode::Empty);
                Ok(MathNode::SubSup { base: Box::new(base), sub: Box::new(sub), sup: Box::new(sup) })
            }
            "sPre" => {
                let sub = self.read_child(el, "sub", depth + 1)?.unwrap_or(MathNode::Empty);
                let sup = self.read_child(el, "sup", depth + 1)?.unwrap_or(MathNode::Empty);
                let base = self.read_child(el, "e", depth + 1)?.unwrap_or(MathNode::Empty);
                Ok(simplify_row(vec![
                    MathNode::SubSup { base: Box::new(MathNode::Empty), sub: Box::new(sub), sup: Box::new(sup) },
                    base,
                ]))
            }
            "rad" => {
                let pr = el.els().find(|e| local(&e.name) == "radPr");
                let hide = omml_hide(pr, "degHide");
                let deg = if hide {
                    None
                } else {
                    self.read_child(el, "deg", depth + 1)?.filter(|d| !matches!(d, MathNode::Empty))
                };
                let base = self.read_child(el, "e", depth + 1)?.unwrap_or(MathNode::Empty);
                Ok(MathNode::Root { deg: deg.map(Box::new), base: Box::new(base) })
            }
            "d" => {
                let pr = el.els().find(|e| local(&e.name) == "dPr");
                let chr = |tag: &str, default: char| -> char {
                    match pr.and_then(|p| p.els().find(|e| local(&e.name) == tag)).and_then(|c| omml_val(c, "m:val")) {
                        None => default,
                        Some("") => '\0',
                        Some(s) => s.chars().next().filter(|c| !c.is_control()).unwrap_or(default),
                    }
                };
                let open = chr("begChr", '(');
                let close = chr("endChr", ')');
                let mut items = Vec::new();
                for child in el.els().filter(|e| local(&e.name) == "e") {
                    if items.len() >= MAX_MATH_GROUP_ITEMS {
                        return Err(EqParseError::TooManyItems);
                    }
                    items.push(self.read_container(child, depth + 1)?);
                }
                let sep = if items.len() > 1 {
                    let s = chr("sepChr", '|');
                    (s != '\0').then_some(s)
                } else {
                    None
                };
                Ok(MathNode::Delim { open, close, sep, items })
            }
            "nary" => {
                let pr = el.els().find(|e| local(&e.name) == "naryPr");
                let op = pr
                    .and_then(|p| p.els().find(|e| local(&e.name) == "chr"))
                    .and_then(|c| omml_val(c, "m:val"))
                    .and_then(|s| s.chars().next())
                    .filter(|c| !c.is_control())
                    .unwrap_or('∫');
                let sub = if omml_hide(pr, "subHide") {
                    None
                } else {
                    self.read_child(el, "sub", depth + 1)?.filter(|n| !matches!(n, MathNode::Empty))
                };
                let sup = if omml_hide(pr, "supHide") {
                    None
                } else {
                    self.read_child(el, "sup", depth + 1)?.filter(|n| !matches!(n, MathNode::Empty))
                };
                let body = self.read_child(el, "e", depth + 1)?.unwrap_or(MathNode::Empty);
                Ok(MathNode::Nary {
                    op,
                    sub: sub.map(Box::new),
                    sup: sup.map(Box::new),
                    body: Box::new(body),
                })
            }
            "m" => {
                let mut rows = Vec::new();
                for mr in el.els().filter(|e| local(&e.name) == "mr") {
                    if rows.len() >= MAX_MATRIX_ROWS {
                        return Err(EqParseError::MatrixTooLarge);
                    }
                    let mut cols = Vec::new();
                    for cell in mr.els().filter(|e| local(&e.name) == "e") {
                        if cols.len() >= MAX_MATRIX_COLS {
                            return Err(EqParseError::MatrixTooLarge);
                        }
                        cols.push(self.read_container(cell, depth + 1)?);
                    }
                    if !cols.is_empty() {
                        rows.push(cols);
                    }
                }
                if rows.is_empty() {
                    Ok(MathNode::Empty)
                } else {
                    Ok(MathNode::Matrix { rows })
                }
            }
            "eqArr" => {
                let mut rows = Vec::new();
                for cell in el.els().filter(|e| local(&e.name) == "e") {
                    if rows.len() >= MAX_MATRIX_ROWS {
                        return Err(EqParseError::MatrixTooLarge);
                    }
                    rows.push(vec![self.read_container(cell, depth + 1)?]);
                }
                if rows.is_empty() {
                    Ok(MathNode::Empty)
                } else {
                    Ok(MathNode::Matrix { rows })
                }
            }
            "limLow" => {
                let base = self.read_child(el, "e", depth + 1)?.unwrap_or(MathNode::Empty);
                let lim = self.read_child(el, "lim", depth + 1)?.unwrap_or(MathNode::Empty);
                Ok(MathNode::Limits { base: Box::new(base), under: Some(Box::new(lim)), over: None })
            }
            "limUpp" => {
                let base = self.read_child(el, "e", depth + 1)?.unwrap_or(MathNode::Empty);
                let lim = self.read_child(el, "lim", depth + 1)?.unwrap_or(MathNode::Empty);
                Ok(MathNode::Limits { base: Box::new(base), under: None, over: Some(Box::new(lim)) })
            }
            "acc" => {
                let pr = el.els().find(|e| local(&e.name) == "accPr");
                let kind = pr
                    .and_then(|p| p.els().find(|e| local(&e.name) == "chr"))
                    .and_then(|c| omml_val(c, "m:val"))
                    .map_or(AccentKind::Hat, AccentKind::from_omml_chr);
                let base = self.read_child(el, "e", depth + 1)?.unwrap_or(MathNode::Empty);
                Ok(MathNode::Accent { kind, base: Box::new(base) })
            }
            "bar" => {
                let pr = el.els().find(|e| local(&e.name) == "barPr");
                let bot = pr
                    .and_then(|p| p.els().find(|e| local(&e.name) == "pos"))
                    .and_then(|p| omml_val(p, "m:val"))
                    == Some("bot");
                let kind = if bot { AccentKind::UnderBar } else { AccentKind::Bar };
                let base = self.read_child(el, "e", depth + 1)?.unwrap_or(MathNode::Empty);
                Ok(MathNode::Accent { kind, base: Box::new(base) })
            }
            "func" => {
                let mut fname = self.read_child(el, "fName", depth + 1)?.unwrap_or(MathNode::Empty);
                if let MathNode::Run { kind, .. } = &mut fname {
                    *kind = MathRunKind::Text;
                }
                let e = self.read_child(el, "e", depth + 1)?.unwrap_or(MathNode::Empty);
                Ok(simplify_row(vec![fname, e]))
            }
            "r" => self.read_omml_run(el),
            _ => Ok(MathNode::Empty),
        }
    }

    fn read_omml_run(&mut self, el: &El) -> Result<MathNode, EqParseError> {
        let rpr = el.els().find(|e| local(&e.name) == "rPr");
        let nor = rpr.is_some_and(|p| p.els().any(|e| local(&e.name) == "nor"));
        let plain = rpr
            .and_then(|p| p.els().find(|e| local(&e.name) == "sty"))
            .and_then(|s| omml_val(s, "m:val"))
            == Some("p");
        let mut text = String::new();
        for child in el.els() {
            if matches!(local(&child.name), "t") {
                for n in &child.kids {
                    if let Node::Text(t) = n {
                        if text.len() + t.len() > MAX_MATH_TEXT {
                            return Err(EqParseError::TooLong);
                        }
                        text.push_str(t);
                    }
                }
            }
        }
        if text.chars().any(char::is_control) {
            return Err(EqParseError::ControlChar);
        }
        if text.is_empty() {
            return Ok(MathNode::Empty);
        }
        if nor {
            return Ok(MathNode::Run { kind: MathRunKind::Text, text: Arc::from(text) });
        }
        // Split mixed identifiers/numbers/operators so `4ac` or `x=y` get proper typography.
        let mut nodes = Vec::new();
        let mut cur = String::new();
        let mut cur_kind: Option<MathRunKind> = None;
        for ch in text.chars() {
            if ch.is_whitespace() {
                if !cur.is_empty() {
                    if let Some(k) = cur_kind.take() {
                        let k = if plain && k == MathRunKind::Ident { MathRunKind::Text } else { k };
                        nodes.push(MathNode::Run { kind: k, text: Arc::from(cur.as_str()) });
                    }
                    cur.clear();
                }
                continue;
            }
            let k = if ch.is_ascii_digit() {
                MathRunKind::Number
            } else if ch == '.' && cur_kind == Some(MathRunKind::Number) {
                MathRunKind::Number
            } else if ch.is_alphabetic() {
                MathRunKind::Ident
            } else {
                MathRunKind::Op
            };
            if cur_kind == Some(k) && k != MathRunKind::Op {
                cur.push(ch);
            } else {
                if !cur.is_empty() {
                    if let Some(pk) = cur_kind.take() {
                        let k_final = if pk == MathRunKind::Ident && (plain || classify_run(&cur) == MathRunKind::Text) {
                            MathRunKind::Text
                        } else {
                            pk
                        };
                        nodes.push(MathNode::Run { kind: k_final, text: Arc::from(cur.as_str()) });
                    }
                    cur.clear();
                }
                cur.push(ch);
                cur_kind = Some(k);
            }
        }
        if !cur.is_empty() {
            if let Some(pk) = cur_kind {
                let k_final = if pk == MathRunKind::Ident && (plain || classify_run(&cur) == MathRunKind::Text) {
                    MathRunKind::Text
                } else {
                    pk
                };
                nodes.push(MathNode::Run { kind: k_final, text: Arc::from(cur) });
            }
        }
        for _ in 0..nodes.len() {
            self.bump()?;
        }
        Ok(simplify_row(nodes))
    }
}

/// Parses an OMML `<m:oMath>` element into a bounded [`Equation`].
#[cfg(feature = "read")]
pub fn read_omml(el: &El, display: bool) -> Result<Equation, EqParseError> {
    let mut r = OmmlReader { nodes: 0 };
    let root = r.read_container(el, 1)?;
    Equation::new(display, root)
}

// ---------- OMML Writer ----------

/// Writes an [`Equation`] as OMML (`<m:oMath>` or `<m:oMathPara><m:oMath>...</m:oMath></m:oMathPara>`).
pub fn write_omml(eq: &Equation, out: &mut String) {
    if eq.display {
        out.push_str("<m:oMathPara><m:oMath>");
        write_omml_node(&eq.root, out);
        out.push_str("</m:oMath></m:oMathPara>");
    } else {
        out.push_str("<m:oMath>");
        write_omml_node(&eq.root, out);
        out.push_str("</m:oMath>");
    }
}

fn write_omml_node(node: &MathNode, out: &mut String) {
    match node {
        MathNode::Empty => {}
        MathNode::Run { kind, text } => {
            out.push_str("<m:r>");
            match kind {
                MathRunKind::Text => out.push_str("<m:rPr><m:nor/></m:rPr>"),
                MathRunKind::Number | MathRunKind::Op => out.push_str(r#"<m:rPr><m:sty m:val="p"/></m:rPr>"#),
                MathRunKind::Ident => {}
            }
            let _ = write!(out, r#"<m:t xml:space="preserve">{}</m:t></m:r>"#, esc(text));
        }
        MathNode::Row(items) => {
            for item in items {
                write_omml_node(item, out);
            }
        }
        MathNode::Frac { num, den, bar } => {
            out.push_str("<m:f>");
            if !bar {
                out.push_str(r#"<m:fPr><m:type m:val="noBar"/></m:fPr>"#);
            }
            out.push_str("<m:num>");
            write_omml_node(num, out);
            out.push_str("</m:num><m:den>");
            write_omml_node(den, out);
            out.push_str("</m:den></m:f>");
        }
        MathNode::Sup { base, sup } => {
            out.push_str("<m:sSup><m:e>");
            write_omml_node(base, out);
            out.push_str("</m:e><m:sup>");
            write_omml_node(sup, out);
            out.push_str("</m:sup></m:sSup>");
        }
        MathNode::Sub { base, sub } => {
            out.push_str("<m:sSub><m:e>");
            write_omml_node(base, out);
            out.push_str("</m:e><m:sub>");
            write_omml_node(sub, out);
            out.push_str("</m:sub></m:sSub>");
        }
        MathNode::SubSup { base, sub, sup } => {
            out.push_str("<m:sSubSup><m:e>");
            write_omml_node(base, out);
            out.push_str("</m:e><m:sub>");
            write_omml_node(sub, out);
            out.push_str("</m:sub><m:sup>");
            write_omml_node(sup, out);
            out.push_str("</m:sup></m:sSubSup>");
        }
        MathNode::Root { deg, base } => {
            out.push_str("<m:rad>");
            match deg {
                None => out.push_str(r#"<m:radPr><m:degHide m:val="1"/></m:radPr><m:deg/>"#),
                Some(d) => {
                    out.push_str("<m:deg>");
                    write_omml_node(d, out);
                    out.push_str("</m:deg>");
                }
            }
            out.push_str("<m:e>");
            write_omml_node(base, out);
            out.push_str("</m:e></m:rad>");
        }
        MathNode::Delim { open, close, sep, items } => {
            let oc = if *open == '\0' { String::new() } else { esc(&open.to_string()) };
            let cc = if *close == '\0' { String::new() } else { esc(&close.to_string()) };
            let _ = write!(out, r#"<m:d><m:dPr><m:begChr m:val="{oc}"/><m:endChr m:val="{cc}"/>"#);
            if let Some(s) = sep {
                let _ = write!(out, r#"<m:sepChr m:val="{}"/>"#, esc(&s.to_string()));
            }
            out.push_str("</m:dPr>");
            if items.is_empty() {
                out.push_str("<m:e/>");
            } else {
                for item in items {
                    out.push_str("<m:e>");
                    write_omml_node(item, out);
                    out.push_str("</m:e>");
                }
            }
            out.push_str("</m:d>");
        }
        MathNode::Nary { op, sub, sup, body } => {
            let _ = write!(out, r#"<m:nary><m:naryPr><m:chr m:val="{}"/>"#, esc(&op.to_string()));
            if sub.is_none() {
                out.push_str(r#"<m:subHide m:val="1"/>"#);
            }
            if sup.is_none() {
                out.push_str(r#"<m:supHide m:val="1"/>"#);
            }
            out.push_str("</m:naryPr><m:sub>");
            if let Some(s) = sub {
                write_omml_node(s, out);
            }
            out.push_str("</m:sub><m:sup>");
            if let Some(s) = sup {
                write_omml_node(s, out);
            }
            out.push_str("</m:sup><m:e>");
            write_omml_node(body, out);
            out.push_str("</m:e></m:nary>");
        }
        MathNode::Limits { base, under, over } => {
            if under.is_some() && over.is_some() {
                out.push_str("<m:limUpp><m:e><m:limLow><m:e>");
                write_omml_node(base, out);
                out.push_str("</m:e><m:lim>");
                if let Some(u) = under {
                    write_omml_node(u, out);
                }
                out.push_str("</m:lim></m:limLow></m:e><m:lim>");
                if let Some(o) = over {
                    write_omml_node(o, out);
                }
                out.push_str("</m:lim></m:limUpp>");
            } else if let Some(u) = under {
                out.push_str("<m:limLow><m:e>");
                write_omml_node(base, out);
                out.push_str("</m:e><m:lim>");
                write_omml_node(u, out);
                out.push_str("</m:lim></m:limLow>");
            } else if let Some(o) = over {
                out.push_str("<m:limUpp><m:e>");
                write_omml_node(base, out);
                out.push_str("</m:e><m:lim>");
                write_omml_node(o, out);
                out.push_str("</m:lim></m:limUpp>");
            } else {
                write_omml_node(base, out);
            }
        }
        MathNode::Accent { kind, base } => match kind {
            AccentKind::Bar => {
                out.push_str(r#"<m:bar><m:barPr><m:pos m:val="top"/></m:barPr><m:e>"#);
                write_omml_node(base, out);
                out.push_str("</m:e></m:bar>");
            }
            AccentKind::UnderBar => {
                out.push_str(r#"<m:bar><m:barPr><m:pos m:val="bot"/></m:barPr><m:e>"#);
                write_omml_node(base, out);
                out.push_str("</m:e></m:bar>");
            }
            _ => {
                let _ = write!(out, r#"<m:acc><m:accPr><m:chr m:val="{}"/></m:accPr><m:e>"#, esc(kind.omml_chr()));
                write_omml_node(base, out);
                out.push_str("</m:e></m:acc>");
            }
        },
        MathNode::Matrix { rows } => {
            out.push_str("<m:m>");
            for row in rows {
                out.push_str("<m:mr>");
                for cell in row {
                    out.push_str("<m:e>");
                    write_omml_node(cell, out);
                    out.push_str("</m:e>");
                }
                out.push_str("</m:mr>");
            }
            out.push_str("</m:m>");
        }
    }
}

// ---------- ODF MathML Reader ----------

#[cfg(feature = "read")]
struct MathMlReader {
    nodes: usize,
}

#[cfg(feature = "read")]
impl MathMlReader {
    fn bump(&mut self) -> Result<(), EqParseError> {
        self.nodes += 1;
        if self.nodes > MAX_EQUATION_NODES {
            return Err(EqParseError::TooManyNodes);
        }
        Ok(())
    }

    fn read_row_children(&mut self, el: &El, depth: usize) -> Result<MathNode, EqParseError> {
        if depth > MAX_EQUATION_DEPTH {
            return Err(EqParseError::TooDeep);
        }
        let mut raw = Vec::new();
        for child in el.els() {
            if matches!(local(&child.name), "annotation" | "annotation-xml") {
                continue;
            }
            if raw.len() >= MAX_MATH_GROUP_ITEMS {
                return Err(EqParseError::TooManyItems);
            }
            raw.push(self.read_el(child, depth + 1)?);
        }
        // Absorb trailing integrand/summand terms into an immediately preceding `Nary` with an empty body.
        let mut items: Vec<MathNode> = Vec::with_capacity(raw.len());
        let mut i = 0;
        while i < raw.len() {
            let cur = raw[i].clone();
            if let MathNode::Nary { op, sub, sup, body } = cur {
                if matches!(body.as_ref(), MathNode::Empty) && i + 1 < raw.len() {
                    let mut body_items = Vec::new();
                    let mut j = i + 1;
                    while j < raw.len() {
                        let stop = matches!(
                            &raw[j],
                            MathNode::Run { kind: MathRunKind::Op, text }
                                if matches!(text.as_ref(), "+" | "-" | "−" | "±" | "∓" | "=" | "≠" | "<" | ">" | "≤" | "≥" | "≈" | "≡" | "→" | "⇒")
                        );
                        if stop {
                            break;
                        }
                        body_items.push(raw[j].clone());
                        j += 1;
                    }
                    if !body_items.is_empty() {
                        items.push(MathNode::Nary {
                            op,
                            sub,
                            sup,
                            body: Box::new(simplify_row(body_items)),
                        });
                        i = j;
                        continue;
                    }
                }
                items.push(MathNode::Nary { op, sub, sup, body });
            } else {
                items.push(cur);
            }
            i += 1;
        }
        self.bump()?;
        Ok(simplify_row(items))
    }

    fn read_leaf_text(&self, el: &El) -> Result<String, EqParseError> {
        let mut out = String::new();
        for k in &el.kids {
            match k {
                Node::Text(t) => {
                    if out.len() + t.len() > MAX_MATH_TEXT {
                        return Err(EqParseError::TooLong);
                    }
                    out.push_str(t);
                }
                Node::El(e) => {
                    let s = self.read_leaf_text(e)?;
                    if out.len() + s.len() > MAX_MATH_TEXT {
                        return Err(EqParseError::TooLong);
                    }
                    out.push_str(&s);
                }
            }
        }
        let trimmed = out.trim();
        if trimmed.chars().any(char::is_control) {
            return Err(EqParseError::ControlChar);
        }
        Ok(trimmed.to_string())
    }

    fn single_nary_char(node: &MathNode) -> Option<char> {
        if let MathNode::Run { text, .. } = node {
            let mut it = text.chars();
            let c = it.next()?;
            if it.next().is_none() && is_nary_op(c) {
                return Some(c);
            }
        }
        None
    }

    fn accent_from_node(node: &MathNode) -> Option<AccentKind> {
        if let MathNode::Run { text, .. } = node {
            return match text.as_ref() {
                "^" | "\u{02C6}" | "\u{0302}" => Some(AccentKind::Hat),
                "_" | "\u{00AF}" | "\u{0304}" | "\u{0332}" => Some(AccentKind::Bar),
                "~" | "\u{02DC}" | "\u{0303}" => Some(AccentKind::Tilde),
                "→" | "\u{20D7}" => Some(AccentKind::Vec),
                "." | "\u{0307}" | "˙" => Some(AccentKind::Dot),
                ".." | "\u{0308}" | "¨" => Some(AccentKind::DDot),
                _ => None,
            };
        }
        None
    }

    fn read_el(&mut self, el: &El, depth: usize) -> Result<MathNode, EqParseError> {
        if depth > MAX_EQUATION_DEPTH {
            return Err(EqParseError::TooDeep);
        }
        self.bump()?;
        match local(&el.name) {
            "math" | "semantics" => {
                if let Some(first) = el.els().find(|e| !matches!(local(&e.name), "annotation" | "annotation-xml")) {
                    if local(&el.name) == "semantics" {
                        return self.read_el(first, depth + 1);
                    }
                }
                self.read_row_children(el, depth)
            }
            "mrow" | "mstyle" | "mpadded" | "mphantom" | "menclose" => {
                if local(&el.name) == "menclose" {
                    let inner = self.read_row_children(el, depth)?;
                    return match el.attr("notation") {
                        Some("top") => Ok(MathNode::Accent { kind: AccentKind::Bar, base: Box::new(inner) }),
                        Some("bottom") => Ok(MathNode::Accent { kind: AccentKind::UnderBar, base: Box::new(inner) }),
                        _ => Ok(inner),
                    };
                }
                self.read_row_children(el, depth)
            }
            "mi" => {
                let t = self.read_leaf_text(el)?;
                if t.is_empty() {
                    return Ok(MathNode::Empty);
                }
                let kind = if el.attr("mathvariant") == Some("normal") || classify_run(&t) == MathRunKind::Text {
                    MathRunKind::Text
                } else {
                    MathRunKind::Ident
                };
                Ok(MathNode::Run { kind, text: Arc::from(t) })
            }
            "mn" => {
                let t = self.read_leaf_text(el)?;
                if t.is_empty() {
                    Ok(MathNode::Empty)
                } else {
                    Ok(MathNode::Run { kind: MathRunKind::Number, text: Arc::from(t) })
                }
            }
            "mo" => {
                let t = self.read_leaf_text(el)?;
                if t.is_empty() {
                    Ok(MathNode::Empty)
                } else if t.chars().count() == 1 && is_nary_op(t.chars().next().expect("1 char")) {
                    Ok(MathNode::Run { kind: MathRunKind::Op, text: Arc::from(t) })
                } else {
                    Ok(MathNode::Run { kind: MathRunKind::Op, text: Arc::from(t) })
                }
            }
            "mtext" | "ms" => {
                let t = self.read_leaf_text(el)?;
                if t.is_empty() {
                    Ok(MathNode::Empty)
                } else {
                    Ok(MathNode::Run { kind: MathRunKind::Text, text: Arc::from(t) })
                }
            }
            "mspace" => Ok(MathNode::Empty),
            "mfrac" => {
                let mut kids = el.els();
                let num = match kids.next() {
                    Some(k) => self.read_el(k, depth + 1)?,
                    None => MathNode::Empty,
                };
                let den = match kids.next() {
                    Some(k) => self.read_el(k, depth + 1)?,
                    None => MathNode::Empty,
                };
                let bar = !matches!(el.attr("linethickness"), Some("0" | "0px" | "0pt" | "0em"));
                Ok(MathNode::Frac { num: Box::new(num), den: Box::new(den), bar })
            }
            "msup" => {
                let mut kids = el.els();
                let base = kids.next().map(|k| self.read_el(k, depth + 1)).transpose()?.unwrap_or(MathNode::Empty);
                let sup = kids.next().map(|k| self.read_el(k, depth + 1)).transpose()?.unwrap_or(MathNode::Empty);
                if let Some(op) = Self::single_nary_char(&base) {
                    return Ok(MathNode::Nary {
                        op,
                        sub: None,
                        sup: (!matches!(sup, MathNode::Empty)).then_some(Box::new(sup)),
                        body: Box::new(MathNode::Empty),
                    });
                }
                Ok(MathNode::Sup { base: Box::new(base), sup: Box::new(sup) })
            }
            "msub" => {
                let mut kids = el.els();
                let base = kids.next().map(|k| self.read_el(k, depth + 1)).transpose()?.unwrap_or(MathNode::Empty);
                let sub = kids.next().map(|k| self.read_el(k, depth + 1)).transpose()?.unwrap_or(MathNode::Empty);
                if let Some(op) = Self::single_nary_char(&base) {
                    return Ok(MathNode::Nary {
                        op,
                        sub: (!matches!(sub, MathNode::Empty)).then_some(Box::new(sub)),
                        sup: None,
                        body: Box::new(MathNode::Empty),
                    });
                }
                Ok(MathNode::Sub { base: Box::new(base), sub: Box::new(sub) })
            }
            "msubsup" => {
                let mut kids = el.els();
                let base = kids.next().map(|k| self.read_el(k, depth + 1)).transpose()?.unwrap_or(MathNode::Empty);
                let sub = kids.next().map(|k| self.read_el(k, depth + 1)).transpose()?.unwrap_or(MathNode::Empty);
                let sup = kids.next().map(|k| self.read_el(k, depth + 1)).transpose()?.unwrap_or(MathNode::Empty);
                if let Some(op) = Self::single_nary_char(&base) {
                    return Ok(MathNode::Nary {
                        op,
                        sub: (!matches!(sub, MathNode::Empty)).then_some(Box::new(sub)),
                        sup: (!matches!(sup, MathNode::Empty)).then_some(Box::new(sup)),
                        body: Box::new(MathNode::Empty),
                    });
                }
                Ok(MathNode::SubSup { base: Box::new(base), sub: Box::new(sub), sup: Box::new(sup) })
            }
            "msqrt" => {
                let base = self.read_row_children(el, depth)?;
                Ok(MathNode::Root { deg: None, base: Box::new(base) })
            }
            "mroot" => {
                let mut kids = el.els();
                let base = kids.next().map(|k| self.read_el(k, depth + 1)).transpose()?.unwrap_or(MathNode::Empty);
                let deg = kids.next().map(|k| self.read_el(k, depth + 1)).transpose()?.unwrap_or(MathNode::Empty);
                Ok(MathNode::Root {
                    deg: (!matches!(deg, MathNode::Empty)).then_some(Box::new(deg)),
                    base: Box::new(base),
                })
            }
            "mfenced" => {
                let open = match el.attr("open") {
                    None => '(',
                    Some("") => '\0',
                    Some(s) => s.chars().next().filter(|c| !c.is_control()).unwrap_or('('),
                };
                let close = match el.attr("close") {
                    None => ')',
                    Some("") => '\0',
                    Some(s) => s.chars().next().filter(|c| !c.is_control()).unwrap_or(')'),
                };
                let mut items = Vec::new();
                for child in el.els() {
                    if items.len() >= MAX_MATH_GROUP_ITEMS {
                        return Err(EqParseError::TooManyItems);
                    }
                    items.push(self.read_el(child, depth + 1)?);
                }
                let sep = if items.len() > 1 {
                    match el.attr("separators") {
                        None => Some(','),
                        Some("") => None,
                        Some(s) => s.chars().next().filter(|c| !c.is_control()),
                    }
                } else {
                    None
                };
                Ok(MathNode::Delim { open, close, sep, items })
            }
            "mtable" => {
                let mut rows = Vec::new();
                for tr in el.els().filter(|e| local(&e.name) == "mtr") {
                    if rows.len() >= MAX_MATRIX_ROWS {
                        return Err(EqParseError::MatrixTooLarge);
                    }
                    let mut cols = Vec::new();
                    for td in tr.els().filter(|e| local(&e.name) == "mtd") {
                        if cols.len() >= MAX_MATRIX_COLS {
                            return Err(EqParseError::MatrixTooLarge);
                        }
                        cols.push(self.read_row_children(td, depth + 1)?);
                    }
                    if !cols.is_empty() {
                        rows.push(cols);
                    }
                }
                if rows.is_empty() {
                    Ok(MathNode::Empty)
                } else {
                    Ok(MathNode::Matrix { rows })
                }
            }
            "munder" => {
                let mut kids = el.els();
                let base = kids.next().map(|k| self.read_el(k, depth + 1)).transpose()?.unwrap_or(MathNode::Empty);
                let under = kids.next().map(|k| self.read_el(k, depth + 1)).transpose()?.unwrap_or(MathNode::Empty);
                if Self::accent_from_node(&under).is_some() {
                    return Ok(MathNode::Accent { kind: AccentKind::UnderBar, base: Box::new(base) });
                }
                if let Some(op) = Self::single_nary_char(&base) {
                    return Ok(MathNode::Nary {
                        op,
                        sub: (!matches!(under, MathNode::Empty)).then_some(Box::new(under)),
                        sup: None,
                        body: Box::new(MathNode::Empty),
                    });
                }
                Ok(MathNode::Limits {
                    base: Box::new(base),
                    under: (!matches!(under, MathNode::Empty)).then_some(Box::new(under)),
                    over: None,
                })
            }
            "mover" => {
                let mut kids = el.els();
                let base = kids.next().map(|k| self.read_el(k, depth + 1)).transpose()?.unwrap_or(MathNode::Empty);
                let over = kids.next().map(|k| self.read_el(k, depth + 1)).transpose()?.unwrap_or(MathNode::Empty);
                if let Some(kind) = Self::accent_from_node(&over) {
                    return Ok(MathNode::Accent { kind, base: Box::new(base) });
                }
                if let Some(op) = Self::single_nary_char(&base) {
                    return Ok(MathNode::Nary {
                        op,
                        sub: None,
                        sup: (!matches!(over, MathNode::Empty)).then_some(Box::new(over)),
                        body: Box::new(MathNode::Empty),
                    });
                }
                Ok(MathNode::Limits {
                    base: Box::new(base),
                    under: None,
                    over: (!matches!(over, MathNode::Empty)).then_some(Box::new(over)),
                })
            }
            "munderover" => {
                let mut kids = el.els();
                let base = kids.next().map(|k| self.read_el(k, depth + 1)).transpose()?.unwrap_or(MathNode::Empty);
                let under = kids.next().map(|k| self.read_el(k, depth + 1)).transpose()?.unwrap_or(MathNode::Empty);
                let over = kids.next().map(|k| self.read_el(k, depth + 1)).transpose()?.unwrap_or(MathNode::Empty);
                let u = (!matches!(under, MathNode::Empty)).then_some(Box::new(under));
                let o = (!matches!(over, MathNode::Empty)).then_some(Box::new(over));
                if let Some(op) = Self::single_nary_char(&base) {
                    return Ok(MathNode::Nary { op, sub: u, sup: o, body: Box::new(MathNode::Empty) });
                }
                Ok(MathNode::Limits { base: Box::new(base), under: u, over: o })
            }
            _ => Ok(MathNode::Empty),
        }
    }
}

/// Parses an ODF MathML `<math:math>` or `<math>` element into a bounded [`Equation`].
#[cfg(feature = "read")]
pub fn read_mathml(el: &El, display_hint: Option<bool>) -> Result<Equation, EqParseError> {
    let display = display_hint.unwrap_or_else(|| el.attr("display") == Some("block"));
    let mut r = MathMlReader { nodes: 0 };
    let root = r.read_el(el, 1)?;
    Equation::new(display, root)
}

// ---------- ODF MathML Writer ----------

/// Writes a full standalone ODF MathML `Object N/content.xml` document.
pub fn write_mathml_document(eq: &Equation) -> String {
    let mut out = String::from(r#"<?xml version="1.0" encoding="UTF-8"?>"#);
    write_mathml(eq, &mut out);
    out
}

/// Writes `<math:math ...>...</math:math>` for an [`Equation`].
pub fn write_mathml(eq: &Equation, out: &mut String) {
    let disp = if eq.display { "block" } else { "inline" };
    let _ = write!(
        out,
        r#"<math:math xmlns:math="http://www.w3.org/1998/Math/MathML" xmlns="http://www.w3.org/1998/Math/MathML" display="{disp}">"#
    );
    write_mathml_node(&eq.root, out);
    out.push_str("</math:math>");
}

fn write_mathml_node(node: &MathNode, out: &mut String) {
    match node {
        MathNode::Empty => out.push_str("<mrow/>"),
        MathNode::Run { kind, text } => match kind {
            MathRunKind::Ident => {
                let _ = write!(out, "<mi>{}</mi>", esc(text));
            }
            MathRunKind::Number => {
                let _ = write!(out, "<mn>{}</mn>", esc(text));
            }
            MathRunKind::Op => {
                let _ = write!(out, "<mo>{}</mo>", esc(text));
            }
            MathRunKind::Text => {
                let _ = write!(out, "<mtext>{}</mtext>", esc(text));
            }
        },
        MathNode::Row(items) => {
            out.push_str("<mrow>");
            for item in items {
                write_mathml_node(item, out);
            }
            out.push_str("</mrow>");
        }
        MathNode::Frac { num, den, bar } => {
            if *bar {
                out.push_str("<mfrac>");
            } else {
                out.push_str(r#"<mfrac linethickness="0">"#);
            }
            write_mathml_node(num, out);
            write_mathml_node(den, out);
            out.push_str("</mfrac>");
        }
        MathNode::Sup { base, sup } => {
            out.push_str("<msup>");
            write_mathml_node(base, out);
            write_mathml_node(sup, out);
            out.push_str("</msup>");
        }
        MathNode::Sub { base, sub } => {
            out.push_str("<msub>");
            write_mathml_node(base, out);
            write_mathml_node(sub, out);
            out.push_str("</msub>");
        }
        MathNode::SubSup { base, sub, sup } => {
            out.push_str("<msubsup>");
            write_mathml_node(base, out);
            write_mathml_node(sub, out);
            write_mathml_node(sup, out);
            out.push_str("</msubsup>");
        }
        MathNode::Root { deg: None, base } => {
            out.push_str("<msqrt>");
            write_mathml_node(base, out);
            out.push_str("</msqrt>");
        }
        MathNode::Root { deg: Some(deg), base } => {
            out.push_str("<mroot>");
            write_mathml_node(base, out);
            write_mathml_node(deg, out);
            out.push_str("</mroot>");
        }
        MathNode::Delim { open, close, sep, items } => {
            let oc = if *open == '\0' { String::new() } else { esc(&open.to_string()) };
            let cc = if *close == '\0' { String::new() } else { esc(&close.to_string()) };
            let sc = sep.map_or(String::new(), |c| esc(&c.to_string()));
            let _ = write!(out, r#"<mfenced open="{oc}" close="{cc}" separators="{sc}">"#);
            for item in items {
                write_mathml_node(item, out);
            }
            out.push_str("</mfenced>");
        }
        MathNode::Nary { op, sub, sup, body } => {
            let has_body = !matches!(body.as_ref(), MathNode::Empty);
            if has_body {
                out.push_str("<mrow>");
            }
            let op_s = esc(&op.to_string());
            match (sub, sup) {
                (Some(l), Some(u)) => {
                    let _ = write!(out, "<munderover><mo>{op_s}</mo>");
                    write_mathml_node(l, out);
                    write_mathml_node(u, out);
                    out.push_str("</munderover>");
                }
                (Some(l), None) => {
                    let _ = write!(out, "<munder><mo>{op_s}</mo>");
                    write_mathml_node(l, out);
                    out.push_str("</munder>");
                }
                (None, Some(u)) => {
                    let _ = write!(out, "<mover><mo>{op_s}</mo>");
                    write_mathml_node(u, out);
                    out.push_str("</mover>");
                }
                (None, None) => {
                    let _ = write!(out, "<mo>{op_s}</mo>");
                }
            }
            if has_body {
                write_mathml_node(body, out);
                out.push_str("</mrow>");
            }
        }
        MathNode::Limits { base, under, over } => match (under, over) {
            (Some(u), Some(o)) => {
                out.push_str("<munderover>");
                write_mathml_node(base, out);
                write_mathml_node(u, out);
                write_mathml_node(o, out);
                out.push_str("</munderover>");
            }
            (Some(u), None) => {
                out.push_str("<munder>");
                write_mathml_node(base, out);
                write_mathml_node(u, out);
                out.push_str("</munder>");
            }
            (None, Some(o)) => {
                out.push_str("<mover>");
                write_mathml_node(base, out);
                write_mathml_node(o, out);
                out.push_str("</mover>");
            }
            (None, None) => write_mathml_node(base, out),
        },
        MathNode::Accent { kind, base } => match kind {
            AccentKind::UnderBar => {
                out.push_str("<munder>");
                write_mathml_node(base, out);
                out.push_str("<mo>_</mo></munder>");
            }
            _ => {
                out.push_str("<mover>");
                write_mathml_node(base, out);
                let _ = write!(out, "<mo>{}</mo></mover>", esc(kind.omml_chr()));
            }
        },
        MathNode::Matrix { rows } => {
            out.push_str("<mtable>");
            for row in rows {
                out.push_str("<mtr>");
                for cell in row {
                    out.push_str("<mtd>");
                    write_mathml_node(cell, out);
                    out.push_str("</mtd>");
                }
                out.push_str("</mtr>");
            }
            out.push_str("</mtable>");
        }
    }
}
