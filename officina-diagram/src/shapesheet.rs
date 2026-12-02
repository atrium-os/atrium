//! ShapeSheet inheritance resolver, mandatory `NURBS`/`POLYLINE` `F`-attribute
//! parsers, and reactive bounded formula engine
//! (docs/spec/officina-diagram.md §4.3, §5.3).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::f64::consts::PI;

use crate::geom::{apply, invert, shape_to_parent, Affine2D, IDENTITY};
use crate::model::*;
use crate::routing::shape_page_affine;
use crate::units::{self, Unit};

// ── Mandatory `F`-attribute parsers for NURBSTo / PolylineTo (§5.2, §5.3) ───

/// Parses Visio's `POLYLINE(xType, yType, x1, y1, ...)` formula string from cell `A`'s `F` attribute.
/// Returns `(x_rel, y_rel, pts)` where `xType == 0` means relative (`x_rel = true`).
pub fn parse_polyline_formula(f: &str) -> Option<(bool, bool, Vec<(f64, f64)>)> {
    let inner = strip_call(f, "POLYLINE")?;
    let args = split_args(inner);
    if args.len() < 2 {
        return None;
    }
    let x_type = parse_num_arg(args[0])?;
    let y_type = parse_num_arg(args[1])?;
    let x_rel = x_type == 0.0;
    let y_rel = y_type == 0.0;
    let rest = &args[2..];
    if rest.len() % 2 != 0 || rest.len() / 2 > MAX_CTRL_PTS {
        return None;
    }
    let mut pts = Vec::with_capacity(rest.len() / 2);
    for pair in rest.chunks_exact(2) {
        let x = parse_num_arg(pair[0])?;
        let y = parse_num_arg(pair[1])?;
        pts.push((x, y));
    }
    Some((x_rel, y_rel, pts))
}

/// Parses Visio's `NURBS(knotLast, degree, xType, yType, x1, y1, k1, w1, ...)` formula string
/// from cell `E`'s `F` attribute. Returns `(knot_last, degree, x_rel, y_rel, pts)`.
pub fn parse_nurbs_formula(f: &str) -> Option<(f64, u8, bool, bool, Vec<NurbsPoint>)> {
    let inner = strip_call(f, "NURBS")?;
    let args = split_args(inner);
    if args.len() < 4 {
        return None;
    }
    let knot_last = parse_num_arg(args[0])?;
    let deg_f = parse_num_arg(args[1])?;
    if !(1.0..=25.0).contains(&deg_f) {
        return None;
    }
    let degree = deg_f.round() as u8;
    let x_rel = parse_num_arg(args[2])? == 0.0;
    let y_rel = parse_num_arg(args[3])? == 0.0;
    let rest = &args[4..];
    if rest.len() % 4 != 0 || rest.len() / 4 > MAX_CTRL_PTS {
        return None;
    }
    let mut pts = Vec::with_capacity(rest.len() / 4);
    for quad in rest.chunks_exact(4) {
        let x = parse_num_arg(quad[0])?;
        let y = parse_num_arg(quad[1])?;
        let knot = parse_num_arg(quad[2])?;
        let weight = parse_num_arg(quad[3])?;
        if weight <= 0.0 {
            return None;
        }
        pts.push(NurbsPoint { x, y, knot, weight });
    }
    Some((knot_last, degree, x_rel, y_rel, pts))
}

fn strip_call<'a>(f: &'a str, name: &str) -> Option<&'a str> {
    let s = f.trim();
    if s.len() > MAX_FORMULA_BYTES {
        return None;
    }
    let open = s.find('(')?;
    if !s[..open].trim().eq_ignore_ascii_case(name) || !s.ends_with(')') {
        return None;
    }
    Some(&s[open + 1..s.len() - 1])
}

fn split_args(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut in_str = false;
    for (i, b) in s.bytes().enumerate() {
        match b {
            b'"' => in_str = !in_str,
            b'(' if !in_str => depth += 1,
            b')' if !in_str => depth = depth.saturating_sub(1),
            b',' if !in_str && depth == 0 => {
                out.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    let tail = s[start..].trim();
    if !tail.is_empty() || !out.is_empty() {
        out.push(tail);
    }
    out
}

fn parse_num_arg(s: &str) -> Option<f64> {
    let (v, u) = units::parse_quantity(s)?;
    units::to_internal(v, u)
}

// ── Master → StyleSheet (3 independent chains) → Defaults resolution (§4.3) ──

/// Resolved effective style of a shape after Master + 3-channel StyleSheet inheritance.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedStyle {
    pub fill: Fill,
    pub stroke: Stroke,
    pub shadow: Option<Shadow>,
    pub opacity: f32,
    pub text_bkgnd: Option<Color>,
    pub text_margin_in: [f64; 4],
    pub v_align: VAlign,
}

impl Default for ResolvedStyle {
    fn default() -> Self {
        ResolvedStyle {
            fill: Fill::Solid(Color::rgb(0xFF, 0xFF, 0xFF)),
            stroke: Stroke::default(),
            shadow: None,
            opacity: 1.0,
            text_bkgnd: None,
            text_margin_in: [0.0556, 0.0556, 0.0556, 0.0556],
            v_align: VAlign::Middle,
        }
    }
}

/// Finds the Master shape corresponding to `shape`, propagating `inherited_master`
/// down Group subshapes that carry only `master_shape_id` (§4.3).
pub fn resolve_master_shape<'a>(
    doc: &'a Diagram,
    shape: &Shape,
    inherited_master: Option<MasterId>,
) -> (Option<MasterId>, Option<&'a Shape>) {
    let mid = shape.master_id.or(inherited_master);
    let Some(m_id) = mid else { return (None, None) };
    let Some(master) = doc.master(m_id) else { return (Some(m_id), None) };
    let target = match shape.master_shape_id {
        Some(msid) => master.find_shape(msid),
        None => master.root_shape(),
    };
    (Some(m_id), target)
}

/// Resolves `shape`'s effective `ResolvedStyle` walking:
/// Local shape → Master shape → 3 independent cycle-guarded `StyleSheet` chains
/// (`line_style`, `fill_style`, `text_style`) → Visio built-in defaults.
pub fn resolve_style(doc: &Diagram, shape: &Shape, inherited_master: Option<MasterId>) -> ResolvedStyle {
    let (_, master_shape) = resolve_master_shape(doc, shape, inherited_master);
    let ms = master_shape.map(|s| &s.style);
    let s = &shape.style;

    let line_id = s.line_style.or_else(|| ms.and_then(|m| m.line_style));
    let fill_id = s.fill_style.or_else(|| ms.and_then(|m| m.fill_style));
    let text_id = s.text_style.or_else(|| ms.and_then(|m| m.text_style));

    let fill = s
        .fill
        .clone()
        .or_else(|| ms.and_then(|m| m.fill.clone()))
        .or_else(|| walk_style_chain(doc, fill_id, |st| st.fill_style, |st| st.style.fill.clone()))
        .unwrap_or_else(|| ResolvedStyle::default().fill);

    let stroke = s
        .stroke
        .clone()
        .or_else(|| ms.and_then(|m| m.stroke.clone()))
        .or_else(|| walk_style_chain(doc, line_id, |st| st.line_style, |st| st.style.stroke.clone()))
        .unwrap_or_default();

    let shadow = s
        .shadow
        .or_else(|| ms.and_then(|m| m.shadow))
        .or_else(|| walk_style_chain(doc, fill_id, |st| st.fill_style, |st| st.style.shadow));

    let opacity = s
        .opacity
        .or_else(|| ms.and_then(|m| m.opacity))
        .or_else(|| walk_style_chain(doc, fill_id, |st| st.fill_style, |st| st.style.opacity))
        .unwrap_or(1.0)
        .clamp(0.0, 1.0);

    let text_bkgnd = s
        .text_bkgnd
        .or_else(|| ms.and_then(|m| m.text_bkgnd))
        .or_else(|| walk_style_chain(doc, text_id, |st| st.text_style, |st| st.style.text_bkgnd));

    let text_margin_in = s
        .text_margin_in
        .or_else(|| ms.and_then(|m| m.text_margin_in))
        .or_else(|| walk_style_chain(doc, text_id, |st| st.text_style, |st| st.style.text_margin_in))
        .unwrap_or([0.0556, 0.0556, 0.0556, 0.0556]);

    let v_align = s
        .v_align
        .or_else(|| ms.and_then(|m| m.v_align))
        .or_else(|| walk_style_chain(doc, text_id, |st| st.text_style, |st| st.style.v_align))
        .unwrap_or(VAlign::Middle);

    ResolvedStyle { fill, stroke, shadow, opacity, text_bkgnd, text_margin_in, v_align }
}

fn walk_style_chain<T>(
    doc: &Diagram,
    start: Option<StyleId>,
    next_id: impl Fn(&StyleSheet) -> Option<StyleId>,
    pick: impl Fn(&StyleSheet) -> Option<T>,
) -> Option<T> {
    let mut cur = start?;
    let mut seen = HashSet::new();
    for _ in 0..MAX_INHERIT_DEPTH {
        if !seen.insert(cur) {
            break;
        }
        let ss = doc.style_sheet(cur)?;
        if let Some(v) = pick(ss) {
            return Some(v);
        }
        cur = next_id(ss)?;
    }
    None
}

/// Resolves a ShapeSheet cell on `shape`, honoring `Del="1"`, `F="Inh"`, and `F="No Formula"`.
pub fn resolve_cell<'a>(doc: &'a Diagram, shape: &'a Shape, name: &str, inherited_master: Option<MasterId>) -> Option<&'a Cell> {
    if let Some(local) = shape.cells.get(name) {
        if local.del {
            return None;
        }
        let is_inh = local.formula.as_deref().is_some_and(|f| f.eq_ignore_ascii_case("Inh"));
        if !is_inh {
            return Some(local);
        }
    }
    let (_, master_shape) = resolve_master_shape(doc, shape, inherited_master);
    if let Some(mc) = master_shape.and_then(|ms| ms.cells.get(name)) {
        if !mc.del {
            return Some(mc);
        }
    }
    // Fall back to line/fill/text StyleSheet cells.
    for start in [shape.style.fill_style, shape.style.line_style, shape.style.text_style] {
        let mut cur = start;
        let mut seen = HashSet::new();
        for _ in 0..MAX_INHERIT_DEPTH {
            let Some(id) = cur else { break };
            if !seen.insert(id) {
                break;
            }
            let Some(ss) = doc.style_sheet(id) else { break };
            if let Some(c) = ss.cells.get(name) {
                if !c.del {
                    return Some(c);
                }
            }
            cur = ss.fill_style.or(ss.line_style).or(ss.text_style);
        }
    }
    None
}

/// Resolves effective geometry sections for `shape`, merging master geometry with local overrides
/// (`Del="1"` suppresses inherited sections by `IX`).
pub fn resolve_geoms(doc: &Diagram, shape: &Shape, inherited_master: Option<MasterId>) -> Vec<GeomSection> {
    let (_, master_shape) = resolve_master_shape(doc, shape, inherited_master);
    let mut by_ix: BTreeMap<u32, GeomSection> = BTreeMap::new();
    if let Some(ms) = master_shape {
        for g in &ms.geoms {
            if !g.del {
                by_ix.insert(g.ix, g.clone());
            }
        }
    }
    for g in &shape.geoms {
        if g.del {
            by_ix.remove(&g.ix);
        } else {
            by_ix.insert(g.ix, g.clone());
        }
    }
    by_ix.into_values().collect()
}

// ── Reactive ShapeSheet Formula Parser & Evaluator (§5.3) ───────────────────

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Num(f64),
    Str(String),
    Bool(bool),
    /// `(sheet_ref, cell_name)` — `sheet_ref = None` means local shape, `Some(0)` means `ThePage`, `Some(u32::MAX)` means `TheDoc`.
    CellRef(Option<u32>, String),
    Unary { op: UnaryOp, expr: Box<Expr> },
    Binary { op: BinOp, lhs: Box<Expr>, rhs: Box<Expr> },
    Call { name: String, args: Vec<Expr> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Neg,
    Pos,
    Not,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Pow,
    Concat,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Num(f64),
    Str(String),
    Ident(String),
    Plus,
    Minus,
    Star,
    Slash,
    Caret,
    Amp,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    LParen,
    RParen,
    Comma,
    Bang,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormulaError {
    TooLong,
    TooDeep,
    Syntax(String),
    Unsupported(String),
    NonFinite,
    Cycle,
    BudgetExceeded,
}

fn tokenize(src: &str) -> Result<Vec<Tok>, FormulaError> {
    if src.len() > MAX_FORMULA_BYTES {
        return Err(FormulaError::TooLong);
    }
    let bytes = src.as_bytes();
    let mut i = 0usize;
    let mut out = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match b {
            b'+' => { out.push(Tok::Plus); i += 1; }
            b'-' => { out.push(Tok::Minus); i += 1; }
            b'*' => { out.push(Tok::Star); i += 1; }
            b'/' => { out.push(Tok::Slash); i += 1; }
            b'^' => { out.push(Tok::Caret); i += 1; }
            b'&' => { out.push(Tok::Amp); i += 1; }
            b'(' => { out.push(Tok::LParen); i += 1; }
            b')' => { out.push(Tok::RParen); i += 1; }
            b',' => { out.push(Tok::Comma); i += 1; }
            b'!' => { out.push(Tok::Bang); i += 1; }
            b'=' => { out.push(Tok::Eq); i += 1; }
            b'<' => {
                if bytes.get(i + 1) == Some(&b'>') {
                    out.push(Tok::Ne);
                    i += 2;
                } else if bytes.get(i + 1) == Some(&b'=') {
                    out.push(Tok::Le);
                    i += 2;
                } else {
                    out.push(Tok::Lt);
                    i += 1;
                }
            }
            b'>' => {
                if bytes.get(i + 1) == Some(&b'=') {
                    out.push(Tok::Ge);
                    i += 2;
                } else {
                    out.push(Tok::Gt);
                    i += 1;
                }
            }
            b'"' => {
                i += 1;
                let mut s = String::new();
                let mut closed = false;
                while i < bytes.len() {
                    if bytes[i] == b'"' {
                        if bytes.get(i + 1) == Some(&b'"') {
                            s.push('"');
                            i += 2;
                        } else {
                            i += 1;
                            closed = true;
                            break;
                        }
                    } else {
                        let ch = src[i..].chars().next().ok_or_else(|| FormulaError::Syntax("utf8".into()))?;
                        s.push(ch);
                        i += ch.len_utf8();
                    }
                }
                if !closed {
                    return Err(FormulaError::Syntax("unterminated string".into()));
                }
                out.push(Tok::Str(s));
            }
            b'0'..=b'9' | b'.' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                    i += 1;
                }
                if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
                    let save = i;
                    i += 1;
                    if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
                        i += 1;
                    }
                    let exp_start = i;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                    if i == exp_start {
                        i = save;
                    }
                }
                let raw = &src[start..i];
                let num: f64 = raw.parse().map_err(|_| FormulaError::Syntax(format!("bad number {raw}")))?;
                if !num.is_finite() {
                    return Err(FormulaError::NonFinite);
                }
                // Optional unit suffix immediately following (with optional spaces, e.g. `10 mm`, `45 deg`, `50%`).
                let ws_save = i;
                while i < bytes.len() && bytes[i] == b' ' {
                    i += 1;
                }
                let unit_start = i;
                if i < bytes.len() && bytes[i] == b'%' {
                    i += 1;
                    let v = units::to_internal(num, Unit::Pct).ok_or(FormulaError::NonFinite)?;
                    out.push(Tok::Num(v));
                } else if i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                        i += 1;
                    }
                    let ustr = &src[unit_start..i];
                    if let Some(u) = Unit::parse(ustr) {
                        // Only treat as unit suffix if not followed by `(` or `!` or `.`.
                        if !matches!(bytes.get(i), Some(b'(' | b'!' | b'.')) {
                            let v = units::to_internal(num, u).ok_or(FormulaError::NonFinite)?;
                            out.push(Tok::Num(v));
                        } else {
                            i = ws_save;
                            out.push(Tok::Num(num));
                        }
                    } else {
                        i = ws_save;
                        out.push(Tok::Num(num));
                    }
                } else {
                    i = ws_save;
                    out.push(Tok::Num(num));
                }
            }
            _ if b.is_ascii_alphabetic() || b == b'_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'.')) {
                    i += 1;
                }
                out.push(Tok::Ident(src[start..i].to_string()));
            }
            _ => return Err(FormulaError::Syntax(format!("unexpected char at {i}"))),
        }
    }
    Ok(out)
}

struct Parser<'a> {
    toks: &'a [Tok],
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a Tok> {
        self.toks.get(self.pos)
    }

    fn bump(&mut self) -> Option<&'a Tok> {
        let t = self.toks.get(self.pos);
        if t.is_some() {
            self.pos += 1;
        }
        t
    }

    fn enter(&mut self) -> Result<(), FormulaError> {
        self.depth += 1;
        if self.depth > MAX_FORMULA_DEPTH {
            return Err(FormulaError::TooDeep);
        }
        Ok(())
    }

    fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn parse_cmp(&mut self) -> Result<Expr, FormulaError> {
        self.enter()?;
        let mut lhs = self.parse_concat()?;
        while let Some(op) = match self.peek() {
            Some(Tok::Eq) => Some(BinOp::Eq),
            Some(Tok::Ne) => Some(BinOp::Ne),
            Some(Tok::Lt) => Some(BinOp::Lt),
            Some(Tok::Le) => Some(BinOp::Le),
            Some(Tok::Gt) => Some(BinOp::Gt),
            Some(Tok::Ge) => Some(BinOp::Ge),
            _ => None,
        } {
            self.bump();
            let rhs = self.parse_concat()?;
            lhs = Expr::Binary { op, lhs: Box::new(lhs), rhs: Box::new(rhs) };
        }
        self.leave();
        Ok(lhs)
    }

    fn parse_concat(&mut self) -> Result<Expr, FormulaError> {
        let mut lhs = self.parse_add()?;
        while matches!(self.peek(), Some(Tok::Amp)) {
            self.bump();
            let rhs = self.parse_add()?;
            lhs = Expr::Binary { op: BinOp::Concat, lhs: Box::new(lhs), rhs: Box::new(rhs) };
        }
        Ok(lhs)
    }

    fn parse_add(&mut self) -> Result<Expr, FormulaError> {
        let mut lhs = self.parse_mul()?;
        while let Some(op) = match self.peek() {
            Some(Tok::Plus) => Some(BinOp::Add),
            Some(Tok::Minus) => Some(BinOp::Sub),
            _ => None,
        } {
            self.bump();
            let rhs = self.parse_mul()?;
            lhs = Expr::Binary { op, lhs: Box::new(lhs), rhs: Box::new(rhs) };
        }
        Ok(lhs)
    }

    fn parse_mul(&mut self) -> Result<Expr, FormulaError> {
        let mut lhs = self.parse_pow()?;
        while let Some(op) = match self.peek() {
            Some(Tok::Star) => Some(BinOp::Mul),
            Some(Tok::Slash) => Some(BinOp::Div),
            _ => None,
        } {
            self.bump();
            let rhs = self.parse_pow()?;
            lhs = Expr::Binary { op, lhs: Box::new(lhs), rhs: Box::new(rhs) };
        }
        Ok(lhs)
    }

    fn parse_pow(&mut self) -> Result<Expr, FormulaError> {
        self.enter()?;
        let res = (|| {
            let lhs = self.parse_unary()?;
            if matches!(self.peek(), Some(Tok::Caret)) {
                self.bump();
                let rhs = self.parse_pow()?;
                return Ok(Expr::Binary { op: BinOp::Pow, lhs: Box::new(lhs), rhs: Box::new(rhs) });
            }
            Ok(lhs)
        })();
        self.leave();
        res
    }

    fn parse_unary(&mut self) -> Result<Expr, FormulaError> {
        self.enter()?;
        let res = match self.peek() {
            Some(Tok::Minus) => {
                self.bump();
                Ok(Expr::Unary { op: UnaryOp::Neg, expr: Box::new(self.parse_unary()?) })
            }
            Some(Tok::Plus) => {
                self.bump();
                Ok(Expr::Unary { op: UnaryOp::Pos, expr: Box::new(self.parse_unary()?) })
            }
            _ => self.parse_primary(),
        };
        self.leave();
        res
    }

    fn parse_primary(&mut self) -> Result<Expr, FormulaError> {
        match self.bump() {
            Some(Tok::Num(v)) => Ok(Expr::Num(*v)),
            Some(Tok::Str(s)) => Ok(Expr::Str(s.clone())),
            Some(Tok::LParen) => {
                let e = self.parse_cmp()?;
                if !matches!(self.bump(), Some(Tok::RParen)) {
                    return Err(FormulaError::Syntax("expected ')'".into()));
                }
                Ok(e)
            }
            Some(Tok::Ident(name)) => {
                if matches!(self.peek(), Some(Tok::LParen)) {
                    self.bump();
                    let mut args = Vec::new();
                    if !matches!(self.peek(), Some(Tok::RParen)) {
                        loop {
                            args.push(self.parse_cmp()?);
                            if matches!(self.peek(), Some(Tok::Comma)) {
                                self.bump();
                            } else {
                                break;
                            }
                        }
                    }
                    if !matches!(self.bump(), Some(Tok::RParen)) {
                        return Err(FormulaError::Syntax("expected ')' after args".into()));
                    }
                    return Ok(Expr::Call { name: name.to_ascii_uppercase(), args });
                }
                if matches!(self.peek(), Some(Tok::Bang)) {
                    self.bump();
                    let Some(Tok::Ident(cell)) = self.bump() else {
                        return Err(FormulaError::Syntax("expected cell name after '!'".into()));
                    };
                    let target = if name.eq_ignore_ascii_case("ThePage") {
                        Some(0)
                    } else if name.eq_ignore_ascii_case("TheDoc") {
                        Some(u32::MAX)
                    } else if let Some(num) = name.strip_prefix("Sheet.").or_else(|| name.strip_prefix("sheet.")) {
                        Some(num.parse::<u32>().map_err(|_| FormulaError::Syntax(format!("bad sheet ref {name}")))?)
                    } else {
                        return Err(FormulaError::Unsupported(format!("sheet ref {name}")));
                    };
                    return Ok(Expr::CellRef(target, cell.clone()));
                }
                if name.eq_ignore_ascii_case("TRUE") {
                    return Ok(Expr::Bool(true));
                }
                if name.eq_ignore_ascii_case("FALSE") {
                    return Ok(Expr::Bool(false));
                }
                Ok(Expr::CellRef(None, name.clone()))
            }
            _ => Err(FormulaError::Syntax("unexpected token".into())),
        }
    }
}

/// Parses a ShapeSheet formula string into a bounded AST.
pub fn parse_formula(src: &str) -> Result<Expr, FormulaError> {
    let toks = tokenize(src)?;
    if toks.is_empty() {
        return Err(FormulaError::Syntax("empty formula".into()));
    }
    let mut p = Parser { toks: &toks, pos: 0, depth: 0 };
    let e = p.parse_cmp()?;
    if p.pos != toks.len() {
        return Err(FormulaError::Syntax("trailing tokens".into()));
    }
    Ok(e)
}

/// Collects every `(target_shape_id, cell_name)` referenced by `expr`.
pub fn collect_deps(expr: &Expr, self_id: ShapeId, out: &mut Vec<(ShapeId, String)>) {
    match expr {
        Expr::CellRef(None, name) => out.push((self_id, name.clone())),
        Expr::CellRef(Some(sid), name) if *sid != 0 && *sid != u32::MAX => out.push((*sid, name.clone())),
        Expr::Unary { expr, .. } => collect_deps(expr, self_id, out),
        Expr::Binary { lhs, rhs, .. } => {
            collect_deps(lhs, self_id, out);
            collect_deps(rhs, self_id, out);
        }
        Expr::Call { name, args } => {
            if matches!(name.as_str(), "LOCTOPAR" | "PARTOLOC" | "LOCTOLOC" | "PARTOPAR") {
                for arg_idx in [1usize, 2usize] {
                    if let Some(Expr::CellRef(target, _)) = args.get(arg_idx) {
                        let sid = target.unwrap_or(self_id);
                        if sid != 0 && sid != u32::MAX {
                            for xf_cell in ["PinX", "PinY", "LocPinX", "LocPinY", "Width", "Height", "Angle"] {
                                out.push((sid, xf_cell.to_string()));
                            }
                        }
                    }
                }
            }
            for a in args {
                collect_deps(a, self_id, out);
            }
        }
        _ => {}
    }
}

/// Returns the total count of foreground (`!is_background`) pages in `doc`.
pub fn foreground_page_count(doc: &Diagram) -> usize {
    doc.pages.iter().filter(|p| !p.is_background).count()
}

/// Returns the 1-based foreground page index for `doc.pages[page_idx]`.
///
/// Returns `0` when `page_idx` is out of bounds or refers to a background page directly.
pub fn foreground_page_number(doc: &Diagram, page_idx: usize) -> usize {
    let Some(page) = doc.pages.get(page_idx) else {
        return 0;
    };
    if page.is_background {
        return 0;
    }
    doc.pages[..=page_idx]
        .iter()
        .filter(|p| !p.is_background)
        .count()
}

/// Looks up a Shape Data property on `shape` (and its master fallback) by `name` or `label`
/// (case-insensitive).
fn find_shape_property<'a>(doc: &'a Diagram, shape: &'a Shape, key: &str) -> Option<&'a ShapeProperty> {
    if let Some(p) = shape
        .properties
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(key))
        .or_else(|| {
            shape
                .properties
                .iter()
                .find(|p| !p.label.is_empty() && p.label.eq_ignore_ascii_case(key))
        })
    {
        return Some(p);
    }
    let (_, master_shape) = resolve_master_shape(doc, shape, None);
    master_shape.and_then(|ms| {
        ms.properties
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(key))
            .or_else(|| {
                ms.properties
                    .iter()
                    .find(|p| !p.label.is_empty() && p.label.eq_ignore_ascii_case(key))
            })
    })
}

fn strip_ascii_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        s.get(prefix.len()..)
    } else {
        None
    }
}

fn read_shape_cell_direct(doc: &Diagram, s: &Shape, name: &str) -> Option<CellVal> {
    // Prefer authoritative typed xform / line_1d / text.xform fields for built-in names
    // so SetShapeXform / SetShapeLine1D edits are never shadowed by stale cached s.cells.
    match name.to_ascii_lowercase().as_str() {
        "pinx" => return Some(CellVal::Num(s.xform.pin_x)),
        "piny" => return Some(CellVal::Num(s.xform.pin_y)),
        "locpinx" => return Some(CellVal::Num(s.xform.loc_pin_x)),
        "locpiny" => return Some(CellVal::Num(s.xform.loc_pin_y)),
        "width" => return Some(CellVal::Num(s.xform.width)),
        "height" => return Some(CellVal::Num(s.xform.height)),
        "angle" => return Some(CellVal::Num(s.xform.angle)),
        "flipx" => return Some(CellVal::Bool(s.xform.flip_x)),
        "flipy" => return Some(CellVal::Bool(s.xform.flip_y)),
        "beginx" => return s.line_1d.map(|l| CellVal::Num(l.begin_x)),
        "beginy" => return s.line_1d.map(|l| CellVal::Num(l.begin_y)),
        "endx" => return s.line_1d.map(|l| CellVal::Num(l.end_x)),
        "endy" => return s.line_1d.map(|l| CellVal::Num(l.end_y)),
        "txtpinx" => return s.text.xform.map(|t| CellVal::Num(t.pin_x)),
        "txtpiny" => return s.text.xform.map(|t| CellVal::Num(t.pin_y)),
        "txtwidth" => return s.text.xform.map(|t| CellVal::Num(t.width)),
        "txtheight" => return s.text.xform.map(|t| CellVal::Num(t.height)),
        "txtangle" => return s.text.xform.map(|t| CellVal::Num(t.angle)),
        _ => {}
    }
    if let Some(c) = s
        .cells
        .get(name)
        .or_else(|| s.cells.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v))
    {
        if !c.del && !matches!(c.val, CellVal::Empty) {
            return Some(c.val.clone());
        }
    }
    if let Some(pname) = strip_ascii_prefix(name, "Prop.") {
        if let Some(p) = find_shape_property(doc, s, pname) {
            return Some(if let Ok(n) = p.value.trim().parse::<f64>() {
                if n.is_finite() {
                    CellVal::Num(n)
                } else {
                    CellVal::Str(p.value.clone())
                }
            } else {
                CellVal::Str(p.value.clone())
            });
        }
    }
    if let Some(c) = resolve_cell(doc, s, name, None) {
        if !matches!(c.val, CellVal::Empty) {
            return Some(c.val.clone());
        }
    }
    // Case-insensitive fallback on master shape cells (e.g. `User.foo` vs `User.Foo`).
    let (_, master_shape) = resolve_master_shape(doc, s, None);
    if let Some(mc) = master_shape.and_then(|ms| {
        ms.cells
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v)
    }) {
        if !mc.del && !matches!(mc.val, CellVal::Empty) {
            return Some(mc.val.clone());
        }
    }
    None
}

/// Reads a named ShapeSheet cell (built-in transform/1D/page cells or explicit `shape.cells`).
pub fn read_cell_val(doc: &Diagram, page_idx: usize, shape_id: ShapeId, name: &str) -> Option<CellVal> {
    let page = doc.pages.get(page_idx)?;
    if shape_id == 0 {
        return match name.to_ascii_lowercase().as_str() {
            "pagewidth" => Some(CellVal::Num(page.width_in)),
            "pageheight" => Some(CellVal::Num(page.height_in)),
            "pagescale" => Some(CellVal::Num(page.page_scale)),
            "drawingscale" => Some(CellVal::Num(page.drawing_scale)),
            "pagename" => Some(CellVal::Str(page.name.clone())),
            "pagenumber" => Some(CellVal::Num(foreground_page_number(doc, page_idx) as f64)),
            "numberofpages" | "pagecount" => Some(CellVal::Num(foreground_page_count(doc) as f64)),
            _ => page
                .cells
                .get(name)
                .or_else(|| page.cells.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v))
                .map(|c| c.val.clone()),
        };
    }
    if shape_id == u32::MAX {
        return match name.to_ascii_lowercase().as_str() {
            "title" | "documenttitle" | "doctitle" => Some(CellVal::Str(doc.title.clone())),
            _ => doc
                .doc_cells
                .get(name)
                .or_else(|| doc.doc_cells.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v))
                .map(|c| c.val.clone()),
        };
    }
    let s = page.shape(shape_id)?;
    read_shape_cell_direct(doc, s, name)
}

#[derive(Debug, Clone, PartialEq)]
enum EvalVal {
    Cell(CellVal),
    Point(f64, f64),
}

impl EvalVal {
    fn into_cell_val(self) -> Result<CellVal, FormulaError> {
        match self {
            EvalVal::Cell(v) => {
                if v.is_finite() {
                    Ok(v)
                } else {
                    Err(FormulaError::NonFinite)
                }
            }
            EvalVal::Point(x, y) => {
                if x.is_finite() && y.is_finite() {
                    Ok(CellVal::Num(x))
                } else {
                    Err(FormulaError::NonFinite)
                }
            }
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            EvalVal::Cell(v) => v.as_f64(),
            EvalVal::Point(x, _) => x.is_finite().then_some(*x),
        }
    }

    fn as_bool(&self) -> bool {
        match self {
            EvalVal::Cell(v) => v.as_bool(),
            EvalVal::Point(x, y) => x.is_finite() && y.is_finite() && (*x != 0.0 || *y != 0.0),
        }
    }

    fn as_point(&self) -> Result<(f64, f64), FormulaError> {
        match self {
            EvalVal::Point(x, y) if x.is_finite() && y.is_finite() => Ok((*x, *y)),
            EvalVal::Cell(v) => {
                let x = v.as_f64().filter(|n| n.is_finite()).ok_or(FormulaError::NonFinite)?;
                Ok((x, 0.0))
            }
            _ => Err(FormulaError::NonFinite),
        }
    }

    fn to_string_val(&self) -> String {
        match self {
            EvalVal::Cell(v) => val_to_string(v),
            EvalVal::Point(x, y) => format!("{x},{y}"),
        }
    }
}

struct EvalCtx<'a> {
    doc: &'a Diagram,
    shape_page_idx: usize,
    display_page_idx: usize,
    self_id: ShapeId,
    self_shape: Option<&'a Shape>,
}

impl<'a> EvalCtx<'a> {
    fn read_cell(&self, target: Option<u32>, name: &str) -> Option<CellVal> {
        match target {
            Some(0) => read_cell_val(self.doc, self.display_page_idx, 0, name),
            Some(u32::MAX) => read_cell_val(self.doc, self.display_page_idx, u32::MAX, name),
            Some(sid) => {
                if sid == self.self_id {
                    if let Some(s) = self.self_shape {
                        return read_shape_cell_direct(self.doc, s, name);
                    }
                }
                read_cell_val(self.doc, self.shape_page_idx, sid, name)
            }
            None => {
                if let Some(s) = self.self_shape {
                    if let Some(v) = read_shape_cell_direct(self.doc, s, name) {
                        return Some(v);
                    }
                } else if let Some(v) = read_cell_val(self.doc, self.shape_page_idx, self.self_id, name) {
                    return Some(v);
                }
                // Bare document/page field identifiers when not shadowed by a shape cell.
                match name.to_ascii_lowercase().as_str() {
                    "pagenumber" => Some(CellVal::Num(foreground_page_number(self.doc, self.display_page_idx) as f64)),
                    "numberofpages" | "pagecount" => Some(CellVal::Num(foreground_page_count(self.doc) as f64)),
                    "pagename" => self.doc.pages.get(self.display_page_idx).map(|p| CellVal::Str(p.name.clone())),
                    "documenttitle" | "doctitle" => Some(CellVal::Str(self.doc.title.clone())),
                    _ => None,
                }
            }
        }
    }

    fn self_xform(&self) -> Option<Xform2D> {
        if let Some(s) = self.self_shape {
            return Some(s.xform);
        }
        self.doc
            .pages
            .get(self.shape_page_idx)
            .and_then(|p| p.shape(self.self_id))
            .map(|s| s.xform)
    }

    fn local_to_page(&self, sid: ShapeId) -> Option<Affine2D> {
        if sid == 0 || sid == u32::MAX {
            return Some(IDENTITY);
        }
        if let Some(page) = self.doc.pages.get(self.shape_page_idx) {
            if let Some(m) = shape_page_affine(page, sid) {
                return Some(m);
            }
        }
        if sid == self.self_id {
            return self.self_shape.map(|s| shape_to_parent(&s.xform));
        }
        None
    }

    fn parent_to_page(&self, sid: ShapeId) -> Affine2D {
        if sid == 0 || sid == u32::MAX {
            return IDENTITY;
        }
        let Some(page) = self.doc.pages.get(self.shape_page_idx) else {
            return IDENTITY;
        };
        if page.top_level.contains(&sid) {
            return IDENTITY;
        }
        let parent = page
            .shapes
            .iter()
            .find(|g| g.kind == ShapeKind::Group && g.children.contains(&sid));
        match parent {
            Some(p) => shape_page_affine(page, p.id).unwrap_or(IDENTITY),
            None => IDENTITY,
        }
    }
}

/// Evaluates `expr` for `self_id` on `page_idx`.
pub fn eval_expr(doc: &Diagram, page_idx: usize, self_id: ShapeId, expr: &Expr) -> Result<CellVal, FormulaError> {
    let mut fuel = 4_096usize;
    let ctx = EvalCtx {
        doc,
        shape_page_idx: page_idx,
        display_page_idx: page_idx,
        self_id,
        self_shape: None,
    };
    eval_inner(&ctx, expr, &mut fuel)?.into_cell_val()
}

fn eval_inner(ctx: &EvalCtx<'_>, expr: &Expr, fuel: &mut usize) -> Result<EvalVal, FormulaError> {
    if *fuel == 0 {
        return Err(FormulaError::BudgetExceeded);
    }
    *fuel -= 1;
    let num = |v: &EvalVal| -> Result<f64, FormulaError> {
        v.as_f64().filter(|x| x.is_finite()).ok_or(FormulaError::NonFinite)
    };
    match expr {
        Expr::Num(v) => {
            if v.is_finite() {
                Ok(EvalVal::Cell(CellVal::Num(*v)))
            } else {
                Err(FormulaError::NonFinite)
            }
        }
        Expr::Str(s) => Ok(EvalVal::Cell(CellVal::Str(s.clone()))),
        Expr::Bool(b) => Ok(EvalVal::Cell(CellVal::Bool(*b))),
        Expr::CellRef(target, name) => {
            let val = ctx.read_cell(*target, name).unwrap_or(CellVal::Num(0.0));
            if !val.is_finite() {
                return Err(FormulaError::NonFinite);
            }
            Ok(EvalVal::Cell(val))
        }
        Expr::Unary { op, expr } => {
            let v = eval_inner(ctx, expr, fuel)?;
            match op {
                UnaryOp::Neg => finite_eval(-num(&v)?),
                UnaryOp::Pos => finite_eval(num(&v)?),
                UnaryOp::Not => Ok(EvalVal::Cell(CellVal::Bool(!v.as_bool()))),
            }
        }
        Expr::Binary { op, lhs, rhs } => {
            let l = eval_inner(ctx, lhs, fuel)?;
            let r = eval_inner(ctx, rhs, fuel)?;
            match op {
                BinOp::Concat => {
                    let s1 = l.to_string_val();
                    let s2 = r.to_string_val();
                    if s1.len().saturating_add(s2.len()) > MAX_FORMULA_BYTES {
                        return Err(FormulaError::TooLong);
                    }
                    Ok(EvalVal::Cell(CellVal::Str(format!("{s1}{s2}"))))
                }
                BinOp::Eq => Ok(EvalVal::Cell(CellVal::Bool(eval_vals_equal(&l, &r)))),
                BinOp::Ne => Ok(EvalVal::Cell(CellVal::Bool(!eval_vals_equal(&l, &r)))),
                BinOp::Lt => Ok(EvalVal::Cell(CellVal::Bool(num(&l)? < num(&r)?))),
                BinOp::Le => Ok(EvalVal::Cell(CellVal::Bool(num(&l)? <= num(&r)?))),
                BinOp::Gt => Ok(EvalVal::Cell(CellVal::Bool(num(&l)? > num(&r)?))),
                BinOp::Ge => Ok(EvalVal::Cell(CellVal::Bool(num(&l)? >= num(&r)?))),
                BinOp::Add => finite_eval(num(&l)? + num(&r)?),
                BinOp::Sub => finite_eval(num(&l)? - num(&r)?),
                BinOp::Mul => finite_eval(num(&l)? * num(&r)?),
                BinOp::Div => {
                    let d = num(&r)?;
                    if d == 0.0 {
                        Err(FormulaError::NonFinite)
                    } else {
                        finite_eval(num(&l)? / d)
                    }
                }
                BinOp::Pow => finite_eval(num(&l)?.powf(num(&r)?)),
            }
        }
        Expr::Call { name, args } => eval_call(ctx, name, args, fuel),
    }
}

fn finite_eval(v: f64) -> Result<EvalVal, FormulaError> {
    if v.is_finite() {
        Ok(EvalVal::Cell(CellVal::Num(v)))
    } else {
        Err(FormulaError::NonFinite)
    }
}

fn finite_point(x: f64, y: f64) -> Result<EvalVal, FormulaError> {
    if x.is_finite() && y.is_finite() {
        Ok(EvalVal::Point(x, y))
    } else {
        Err(FormulaError::NonFinite)
    }
}

fn val_to_string(v: &CellVal) -> String {
    match v {
        CellVal::Str(s) => s.clone(),
        CellVal::Num(n) => format_number_clean(*n),
        CellVal::Bool(b) => if *b { "TRUE".into() } else { "FALSE".into() },
        CellVal::Empty => String::new(),
    }
}

fn eval_vals_equal(a: &EvalVal, b: &EvalVal) -> bool {
    match (a, b) {
        (EvalVal::Point(x1, y1), EvalVal::Point(x2, y2)) => {
            (x1 - x2).abs() < 1e-12 && (y1 - y2).abs() < 1e-12
        }
        _ => match (a.as_f64(), b.as_f64()) {
            (Some(x), Some(y)) => (x - y).abs() < 1e-12,
            _ => a.to_string_val() == b.to_string_val(),
        },
    }
}

fn extract_sheet_ref(ctx: &EvalCtx<'_>, expr: &Expr, fuel: &mut usize) -> Result<ShapeId, FormulaError> {
    if *fuel == 0 {
        return Err(FormulaError::BudgetExceeded);
    }
    if let Expr::CellRef(target, _) = expr {
        *fuel -= 1;
        return Ok(target.unwrap_or(ctx.self_id));
    }
    let val = eval_inner(ctx, expr, fuel)?;
    if let Some(n) = val.as_f64() {
        if n >= 0.0 && n <= u32::MAX as f64 {
            return Ok(n.round() as u32);
        }
    }
    Ok(ctx.self_id)
}

/// Resolves a Visio `THEMEVAL` key against `theme`.
fn resolve_theme_val(theme: &Theme, key: &str, second_num: Option<f64>) -> Option<CellVal> {
    let lower = key.trim().to_ascii_lowercase();
    let slot = match lower.as_str() {
        "fillcolor" | "fillcolor2" | "fillforegnd" | "quickstylefillcolor" => Some(4),
        "linecolor" | "linecolor2" | "quickstylelinecolor" | "connectorcolor" => Some(2),
        "fontcolor" | "textcolor" | "quickstylefontcolor" => Some(0),
        "backgroundcolor" | "bgcolor" | "bkgndcolor" | "fillbkgnd" => Some(1),
        "shadowcolor" | "quickstyleshadowcolor" => Some(0),
        "darkcolor1" | "dark1" | "dk1" => Some(0),
        "lightcolor1" | "light1" | "lt1" => Some(1),
        "darkcolor2" | "dark2" | "dk2" => Some(2),
        "lightcolor2" | "light2" | "lt2" => Some(3),
        "accentcolor1" | "accent1" => Some(4),
        "accentcolor2" | "accent2" => Some(5),
        "accentcolor3" | "accent3" => Some(6),
        "accentcolor4" | "accent4" => Some(7),
        "accentcolor5" | "accent5" => Some(8),
        "accentcolor6" | "accent6" => Some(9),
        "hyperlink" | "hyperlinkcolor" | "hlink" => Some(10),
        "followedhyperlink" | "followedhyperlinkcolor" | "folhlink" => Some(11),
        "accentcolor" => {
            if let Some(n) = second_num {
                if n.is_finite() && n >= 0.0 {
                    Some((n.round() as usize).min(11))
                } else {
                    Some(4)
                }
            } else {
                Some(4)
            }
        }
        "majorfont" | "headingfont" => return Some(CellVal::Str(theme.major_font.clone())),
        "minorfont" | "bodyfont" | "font" => return Some(CellVal::Str(theme.minor_font.clone())),
        "themename" => return Some(CellVal::Str(theme.name.clone())),
        other => other.parse::<usize>().ok().filter(|&n| n < theme.colors.len()),
    };
    slot.and_then(|idx| theme.colors.get(idx).map(|&rgb24| CellVal::Num((rgb24 & 0x00FF_FFFF) as f64)))
}

/// Converts Visio `HSL(hue, sat, lum)` (`hue` in `0..255`, `sat`/`lum` in `0..240`) to packed `0xRRGGBB`.
fn visio_hsl_to_rgb24(h_in: f64, s_in: f64, l_in: f64) -> u32 {
    let h = (h_in / 255.0).rem_euclid(1.0);
    let s = (s_in / 240.0).clamp(0.0, 1.0);
    let l = (l_in / 240.0).clamp(0.0, 1.0);
    let hue2rgb = |p: f64, q: f64, mut t: f64| -> f64 {
        if t < 0.0 {
            t += 1.0;
        }
        if t > 1.0 {
            t -= 1.0;
        }
        if t < 1.0 / 6.0 {
            return p + (q - p) * 6.0 * t;
        }
        if t < 0.5 {
            return q;
        }
        if t < 2.0 / 3.0 {
            return p + (q - p) * (2.0 / 3.0 - t) * 6.0;
        }
        p
    };
    let (r, g, b) = if s == 0.0 {
        (l, l, l)
    } else {
        let q = if l < 0.5 { l * (1.0 + s) } else { l + s - l * s };
        let p = 2.0 * l - q;
        (
            hue2rgb(p, q, h + 1.0 / 3.0),
            hue2rgb(p, q, h),
            hue2rgb(p, q, h - 1.0 / 3.0),
        )
    };
    let rb = (r * 255.0).round().clamp(0.0, 255.0) as u32;
    let gb = (g * 255.0).round().clamp(0.0, 255.0) as u32;
    let bb = (b * 255.0).round().clamp(0.0, 255.0) as u32;
    (rb << 16) | (gb << 8) | bb
}

fn normalize_tint_shade_amt(v: f64) -> f64 {
    if v <= 1.0 {
        v.clamp(0.0, 1.0)
    } else if v <= 100.0 {
        (v / 100.0).clamp(0.0, 1.0)
    } else {
        (v / 240.0).clamp(0.0, 1.0)
    }
}

fn eval_call(
    ctx: &EvalCtx<'_>,
    name: &str,
    args: &[Expr],
    fuel: &mut usize,
) -> Result<EvalVal, FormulaError> {
    let mut ev_num = |i: usize| -> Result<f64, FormulaError> {
        let e = args.get(i).ok_or_else(|| FormulaError::Syntax(format!("{name}: missing arg {i}")))?;
        eval_inner(ctx, e, fuel)?
            .as_f64()
            .filter(|v| v.is_finite())
            .ok_or(FormulaError::NonFinite)
    };
    match name {
        "GUARD" | "THEMEGUARD" => {
            let e = args.first().ok_or_else(|| FormulaError::Syntax(format!("{name} requires 1 arg")))?;
            eval_inner(ctx, e, fuel)
        }
        "SETATREF" => {
            // SETATREF(ref [, setExpr [, ignoreEval]]) -> evaluates ref.
            let e = args.first().ok_or_else(|| FormulaError::Syntax("SETATREF requires 1+ args".into()))?;
            eval_inner(ctx, e, fuel)
        }
        "SETATREFEXPR" => {
            if let Some(e) = args.first() {
                eval_inner(ctx, e, fuel)
            } else {
                Ok(EvalVal::Cell(CellVal::Num(0.0)))
            }
        }
        "IF" => {
            if args.len() < 3 {
                return Err(FormulaError::Syntax("IF requires 3 args".into()));
            }
            let cond = eval_inner(ctx, &args[0], fuel)?.as_bool();
            eval_inner(ctx, if cond { &args[1] } else { &args[2] }, fuel)
        }
        "AND" => {
            for a in args {
                if !eval_inner(ctx, a, fuel)?.as_bool() {
                    return Ok(EvalVal::Cell(CellVal::Bool(false)));
                }
            }
            Ok(EvalVal::Cell(CellVal::Bool(true)))
        }
        "OR" => {
            for a in args {
                if eval_inner(ctx, a, fuel)?.as_bool() {
                    return Ok(EvalVal::Cell(CellVal::Bool(true)));
                }
            }
            Ok(EvalVal::Cell(CellVal::Bool(false)))
        }
        "NOT" => {
            let e = args.first().ok_or_else(|| FormulaError::Syntax("NOT requires 1 arg".into()))?;
            Ok(EvalVal::Cell(CellVal::Bool(!eval_inner(ctx, e, fuel)?.as_bool())))
        }
        "MIN" => {
            if args.is_empty() {
                return Err(FormulaError::Syntax("MIN requires 1+ args".into()));
            }
            let mut best = ev_num(0)?;
            for i in 1..args.len() {
                best = best.min(ev_num(i)?);
            }
            finite_eval(best)
        }
        "MAX" => {
            if args.is_empty() {
                return Err(FormulaError::Syntax("MAX requires 1+ args".into()));
            }
            let mut best = ev_num(0)?;
            for i in 1..args.len() {
                best = best.max(ev_num(i)?);
            }
            finite_eval(best)
        }
        "ABS" => finite_eval(ev_num(0)?.abs()),
        "SIGN" => {
            let x = ev_num(0)?;
            finite_eval(if x > 0.0 { 1.0 } else if x < 0.0 { -1.0 } else { 0.0 })
        }
        "SQRT" => {
            let x = ev_num(0)?;
            if x < 0.0 { Err(FormulaError::NonFinite) } else { finite_eval(x.sqrt()) }
        }
        "POW" => finite_eval(ev_num(0)?.powf(ev_num(1)?)),
        "PI" => Ok(EvalVal::Cell(CellVal::Num(PI))),
        "SIN" => finite_eval(ev_num(0)?.sin()),
        "COS" => finite_eval(ev_num(0)?.cos()),
        "TAN" => finite_eval(ev_num(0)?.tan()),
        "ASIN" => finite_eval(ev_num(0)?.asin()),
        "ACOS" => finite_eval(ev_num(0)?.acos()),
        "ATAN2" => finite_eval(ev_num(0)?.atan2(ev_num(1)?)),
        "RAD" => finite_eval(ev_num(0)? * (PI / 180.0)),
        "DEG" => finite_eval(ev_num(0)? * (180.0 / PI)),
        "INT" | "FLOOR" => finite_eval(ev_num(0)?.floor()),
        "CEILING" | "CEIL" => finite_eval(ev_num(0)?.ceil()),
        "ROUND" => {
            let x = ev_num(0)?;
            let digits = if args.len() >= 2 { ev_num(1)?.round() as i32 } else { 0 };
            let factor = 10f64.powi(digits.clamp(-12, 12));
            finite_eval((x * factor).round() / factor)
        }
        "MODULUS" => {
            let a = ev_num(0)?;
            let b = ev_num(1)?;
            if b == 0.0 { Err(FormulaError::NonFinite) } else { finite_eval(a.rem_euclid(b)) }
        }
        "BOUND" => {
            let v = ev_num(0)?;
            let lo = ev_num(2)?;
            let hi = ev_num(3)?;
            finite_eval(v.clamp(lo.min(hi), lo.max(hi)))
        }
        "THEMEVAL" => {
            if args.is_empty() {
                return Ok(EvalVal::Cell(CellVal::Num((ctx.doc.theme.colors[4] & 0x00FF_FFFF) as f64)));
            }
            let first = eval_inner(ctx, &args[0], fuel)?;
            match first {
                EvalVal::Cell(CellVal::Str(ref key)) => {
                    let second_num = if key.trim().eq_ignore_ascii_case("accentcolor") {
                        match args.get(1) {
                            Some(e) => eval_inner(ctx, e, fuel)?.as_f64(),
                            None => None,
                        }
                    } else {
                        None
                    };
                    if let Some(resolved) = resolve_theme_val(&ctx.doc.theme, key, second_num) {
                        return Ok(EvalVal::Cell(resolved));
                    }
                    if let Some(default_arg) = args.get(1) {
                        eval_inner(ctx, default_arg, fuel)
                    } else {
                        Ok(EvalVal::Cell(CellVal::Num(0.0)))
                    }
                }
                other => {
                    if let Some(slot_f) = other.as_f64() {
                        if slot_f >= 0.0 && (slot_f.round() as usize) < ctx.doc.theme.colors.len() {
                            let rgb24 = ctx.doc.theme.colors[slot_f.round() as usize] & 0x00FF_FFFF;
                            return Ok(EvalVal::Cell(CellVal::Num(rgb24 as f64)));
                        }
                    }
                    if let Some(default_arg) = args.get(1) {
                        eval_inner(ctx, default_arg, fuel)
                    } else {
                        Ok(EvalVal::Cell(CellVal::Num(0.0)))
                    }
                }
            }
        }
        "RGB" => {
            let r = ev_num(0)?.round().clamp(0.0, 255.0) as u32;
            let g = ev_num(1)?.round().clamp(0.0, 255.0) as u32;
            let b = ev_num(2)?.round().clamp(0.0, 255.0) as u32;
            Ok(EvalVal::Cell(CellVal::Num(((r << 16) | (g << 8) | b) as f64)))
        }
        "HSL" => {
            let h = ev_num(0)?;
            let s = ev_num(1)?;
            let l = ev_num(2)?;
            Ok(EvalVal::Cell(CellVal::Num(visio_hsl_to_rgb24(h, s, l) as f64)))
        }
        "TINT" | "MSOTINT" => {
            let base = ev_num(0)?.round().clamp(0.0, 0x00FF_FFFF as f64) as u32;
            let amt = normalize_tint_shade_amt(ev_num(1)?);
            let r = ((base >> 16) & 0xFF) as f64;
            let g = ((base >> 8) & 0xFF) as f64;
            let b = (base & 0xFF) as f64;
            let nr = (r + (255.0 - r) * amt).round().clamp(0.0, 255.0) as u32;
            let ng = (g + (255.0 - g) * amt).round().clamp(0.0, 255.0) as u32;
            let nb = (b + (255.0 - b) * amt).round().clamp(0.0, 255.0) as u32;
            Ok(EvalVal::Cell(CellVal::Num(((nr << 16) | (ng << 8) | nb) as f64)))
        }
        "SHADE" | "MSOSHADE" => {
            let base = ev_num(0)?.round().clamp(0.0, 0x00FF_FFFF as f64) as u32;
            let amt = normalize_tint_shade_amt(ev_num(1)?);
            let s = 1.0 - amt;
            let r = (((base >> 16) & 0xFF) as f64 * s).round().clamp(0.0, 255.0) as u32;
            let g = (((base >> 8) & 0xFF) as f64 * s).round().clamp(0.0, 255.0) as u32;
            let b = ((base & 0xFF) as f64 * s).round().clamp(0.0, 255.0) as u32;
            Ok(EvalVal::Cell(CellVal::Num(((r << 16) | (g << 8) | b) as f64)))
        }
        "PNT" => {
            let x = ev_num(0)?;
            let y = ev_num(1)?;
            finite_point(x, y)
        }
        "PNTX" => {
            let e = args.first().ok_or_else(|| FormulaError::Syntax("PNTX requires 1 arg".into()))?;
            let v = eval_inner(ctx, e, fuel)?;
            match v {
                EvalVal::Point(x, _) => finite_eval(x),
                other => finite_eval(other.as_f64().ok_or(FormulaError::NonFinite)?),
            }
        }
        "PNTY" => {
            if args.len() >= 2 {
                return finite_eval(ev_num(1)?);
            }
            let e = args.first().ok_or_else(|| FormulaError::Syntax("PNTY requires 1 arg".into()))?;
            let v = eval_inner(ctx, e, fuel)?;
            match v {
                EvalVal::Point(_, y) => finite_eval(y),
                other => finite_eval(other.as_f64().ok_or(FormulaError::NonFinite)?),
            }
        }
        "PAR" => {
            let (lx, ly) = if args.len() >= 2 {
                (ev_num(0)?, ev_num(1)?)
            } else {
                let e = args.first().ok_or_else(|| FormulaError::Syntax("PAR requires 1 arg".into()))?;
                eval_inner(ctx, e, fuel)?.as_point()?
            };
            let m = ctx.self_xform().map(|xf| shape_to_parent(&xf)).unwrap_or(IDENTITY);
            let (px, py) = apply(&m, lx, ly);
            finite_point(px, py)
        }
        "LOC" => {
            let (px, py) = if args.len() >= 2 {
                (ev_num(0)?, ev_num(1)?)
            } else {
                let e = args.first().ok_or_else(|| FormulaError::Syntax("LOC requires 1 arg".into()))?;
                eval_inner(ctx, e, fuel)?.as_point()?
            };
            let m = ctx.self_xform().map(|xf| shape_to_parent(&xf)).unwrap_or(IDENTITY);
            let inv = invert(&m).ok_or(FormulaError::NonFinite)?;
            let (lx, ly) = apply(&inv, px, py);
            finite_point(lx, ly)
        }
        "LOCTOPAR" => {
            let e0 = args.first().ok_or_else(|| FormulaError::Syntax("LOCTOPAR requires 1+ args".into()))?;
            let (x, y) = eval_inner(ctx, e0, fuel)?.as_point()?;
            let src_id = match args.get(1) {
                Some(e) => extract_sheet_ref(ctx, e, fuel)?,
                None => ctx.self_id,
            };
            let dst_id = match args.get(2) {
                Some(e) => extract_sheet_ref(ctx, e, fuel)?,
                None => ctx.self_id,
            };
            let m_src = ctx.local_to_page(src_id).unwrap_or(IDENTITY);
            let m_dst_par = ctx.parent_to_page(dst_id);
            let m_dst_par_inv = invert(&m_dst_par).ok_or(FormulaError::NonFinite)?;
            let (pg_x, pg_y) = apply(&m_src, x, y);
            let (ox, oy) = apply(&m_dst_par_inv, pg_x, pg_y);
            finite_point(ox, oy)
        }
        "PARTOLOC" => {
            let e0 = args.first().ok_or_else(|| FormulaError::Syntax("PARTOLOC requires 1+ args".into()))?;
            let (x, y) = eval_inner(ctx, e0, fuel)?.as_point()?;
            let src_id = match args.get(1) {
                Some(e) => extract_sheet_ref(ctx, e, fuel)?,
                None => ctx.self_id,
            };
            let dst_id = match args.get(2) {
                Some(e) => extract_sheet_ref(ctx, e, fuel)?,
                None => ctx.self_id,
            };
            let m_src_par = ctx.parent_to_page(src_id);
            let m_dst = ctx.local_to_page(dst_id).unwrap_or(IDENTITY);
            let m_dst_inv = invert(&m_dst).ok_or(FormulaError::NonFinite)?;
            let (pg_x, pg_y) = apply(&m_src_par, x, y);
            let (ox, oy) = apply(&m_dst_inv, pg_x, pg_y);
            finite_point(ox, oy)
        }
        "LOCTOLOC" => {
            let e0 = args.first().ok_or_else(|| FormulaError::Syntax("LOCTOLOC requires 1+ args".into()))?;
            let (x, y) = eval_inner(ctx, e0, fuel)?.as_point()?;
            let src_id = match args.get(1) {
                Some(e) => extract_sheet_ref(ctx, e, fuel)?,
                None => ctx.self_id,
            };
            let dst_id = match args.get(2) {
                Some(e) => extract_sheet_ref(ctx, e, fuel)?,
                None => ctx.self_id,
            };
            let m_src = ctx.local_to_page(src_id).unwrap_or(IDENTITY);
            let m_dst = ctx.local_to_page(dst_id).unwrap_or(IDENTITY);
            let m_dst_inv = invert(&m_dst).ok_or(FormulaError::NonFinite)?;
            let (pg_x, pg_y) = apply(&m_src, x, y);
            let (ox, oy) = apply(&m_dst_inv, pg_x, pg_y);
            finite_point(ox, oy)
        }
        "PARTOPAR" => {
            let e0 = args.first().ok_or_else(|| FormulaError::Syntax("PARTOPAR requires 1+ args".into()))?;
            let (x, y) = eval_inner(ctx, e0, fuel)?.as_point()?;
            let src_id = match args.get(1) {
                Some(e) => extract_sheet_ref(ctx, e, fuel)?,
                None => ctx.self_id,
            };
            let dst_id = match args.get(2) {
                Some(e) => extract_sheet_ref(ctx, e, fuel)?,
                None => ctx.self_id,
            };
            let m_src_par = ctx.parent_to_page(src_id);
            let m_dst_par = ctx.parent_to_page(dst_id);
            let m_dst_par_inv = invert(&m_dst_par).ok_or(FormulaError::NonFinite)?;
            let (pg_x, pg_y) = apply(&m_src_par, x, y);
            let (ox, oy) = apply(&m_dst_par_inv, pg_x, pg_y);
            finite_point(ox, oy)
        }
        "STRSAME" => {
            let a = eval_inner(ctx, args.first().ok_or_else(|| FormulaError::Syntax("STRSAME".into()))?, fuel)?.to_string_val();
            let b = eval_inner(ctx, args.get(1).ok_or_else(|| FormulaError::Syntax("STRSAME".into()))?, fuel)?.to_string_val();
            let ci = args
                .get(2)
                .map(|e| eval_inner(ctx, e, fuel).map(|v| v.as_bool()))
                .transpose()?
                .unwrap_or(false);
            Ok(EvalVal::Cell(CellVal::Bool(if ci { a.eq_ignore_ascii_case(&b) } else { a == b })))
        }
        "FORMAT" => {
            let e0 = args.first().ok_or_else(|| FormulaError::Syntax("FORMAT requires 1+ args".into()))?;
            let val = eval_inner(ctx, e0, fuel)?.into_cell_val()?;
            let fmt = match args.get(1) {
                Some(e) => eval_inner(ctx, e, fuel)?.to_string_val(),
                None => String::new(),
            };
            let formatted = format_cell_val(&val, &fmt);
            if formatted.len() > MAX_FORMULA_BYTES {
                return Err(FormulaError::TooLong);
            }
            Ok(EvalVal::Cell(CellVal::Str(formatted)))
        }
        "PAGENUMBER" => Ok(EvalVal::Cell(CellVal::Num(foreground_page_number(ctx.doc, ctx.display_page_idx) as f64))),
        "PAGECOUNT" | "NUMBEROFPAGES" => Ok(EvalVal::Cell(CellVal::Num(foreground_page_count(ctx.doc) as f64))),
        "PAGENAME" => Ok(EvalVal::Cell(CellVal::Str(
            ctx.doc.pages.get(ctx.display_page_idx).map(|p| p.name.clone()).unwrap_or_default(),
        ))),
        "DOCUMENTTITLE" | "DOCTITLE" | "DOCNAME" => Ok(EvalVal::Cell(CellVal::Str(ctx.doc.title.clone()))),
        "DIMFORMAT" => {
            let len_in = ev_num(0)?;
            let unit_str = match args.get(1) {
                Some(e) => eval_inner(ctx, e, fuel)?.to_string_val(),
                None => String::new(),
            };
            let parsed = crate::dimension::DimensionUnit::parse(&unit_str)
                .unwrap_or(crate::dimension::DimensionUnit::AutoPageScale);
            let effective = match ctx.doc.pages.get(ctx.display_page_idx) {
                Some(page) => parsed.resolve_for_unit(page.unit),
                None => parsed,
            };
            Ok(EvalVal::Cell(CellVal::Str(
                crate::dimension::format_dimension_length(len_in, effective),
            )))
        }
        _ => Err(FormulaError::Unsupported(name.to_string())),
    }
}

// ── Live Dynamic Text Field (`<fld>`) Evaluation ─────────────────────────────

fn format_number_clean(v: f64) -> String {
    if !v.is_finite() {
        return String::new();
    }
    let v = if v.abs() < 1e-12 { 0.0 } else { v };
    if (v - v.round()).abs() < 1e-9 && v.abs() < 1e15 {
        return format!("{}", v.round() as i64);
    }
    let s = format!("{v:.6}");
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    if trimmed == "-0" {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

fn format_cell_val(val: &CellVal, format: &str) -> String {
    match val {
        CellVal::Str(s) => s.clone(),
        CellVal::Bool(b) => if *b { "TRUE".into() } else { "FALSE".into() },
        CellVal::Empty => String::new(),
        CellVal::Num(v) => {
            if !v.is_finite() {
                return String::new();
            }
            let fmt = format.trim();
            if fmt.is_empty() {
                return format_number_clean(*v);
            }
            // Support common numeric format patterns such as `"0"`, `"0.00"`, `"0.0 in"`, `"0%"`.
            if let Some(dot_pos) = fmt.find('.') {
                let after = &fmt[dot_pos + 1..];
                let raw_decimals = after.bytes().take_while(|&b| b == b'0' || b == b'#').count();
                let decimals = raw_decimals.min(8);
                let suffix = after.get(raw_decimals..).unwrap_or("");
                let scaled = if suffix.starts_with('%') { *v * 100.0 } else { *v };
                if !scaled.is_finite() {
                    return String::new();
                }
                let clean = if scaled.abs() < 1e-12 { 0.0 } else { scaled };
                format!("{clean:.decimals$}{suffix}")
            } else if fmt.starts_with('0') || fmt.starts_with('#') {
                let digits = fmt.bytes().take_while(|&b| b == b'0' || b == b'#').count();
                let suffix = fmt.get(digits..).unwrap_or("");
                let scaled = if suffix.starts_with('%') { *v * 100.0 } else { *v };
                if !scaled.is_finite() {
                    return String::new();
                }
                let clean = if scaled.abs() < 1e-12 { 0.0 } else { scaled };
                if clean.abs() < 1e15 {
                    format!("{}{suffix}", clean.round() as i64)
                } else {
                    format!("{clean:.0}{suffix}")
                }
            } else {
                format_number_clean(*v)
            }
        }
    }
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Evaluates a single `<fld>` formula for `shape` living on `shape_page_idx` while rendered
/// in the context of `display_page_idx` (e.g., a foreground page referencing a background
/// title block). Returns `None` when unresolvable so callers fall back to `TextField::cached`.
pub fn resolve_field_value(
    doc: &Diagram,
    shape_page_idx: usize,
    display_page_idx: usize,
    shape: &Shape,
    formula: &str,
    format: &str,
) -> Option<String> {
    let trimmed = formula.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_FORMULA_BYTES {
        return None;
    }

    // Fast path for canonical Visio `<fld>` identifiers (including `Prop.<Label with spaces>`).
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "pagenumber" | "pagenumber()" => {
            let n = foreground_page_number(doc, display_page_idx);
            if n == 0 {
                return None;
            }
            return Some(format_cell_val(&CellVal::Num(n as f64), format));
        }
        "numberofpages" | "numberofpages()" | "pagecount" | "pagecount()" => {
            let n = foreground_page_count(doc);
            if n == 0 {
                return None;
            }
            return Some(format_cell_val(&CellVal::Num(n as f64), format));
        }
        "pagename" | "pagename()" => {
            let page = doc.pages.get(display_page_idx)?;
            return Some(page.name.clone());
        }
        "documenttitle" | "documenttitle()" | "doctitle" | "doctitle()" | "docname" | "docname()" => {
            return Some(doc.title.clone());
        }
        "width" => {
            return shape
                .xform
                .width
                .is_finite()
                .then(|| format_cell_val(&CellVal::Num(shape.xform.width), format));
        }
        "height" => {
            return shape
                .xform
                .height
                .is_finite()
                .then(|| format_cell_val(&CellVal::Num(shape.xform.height), format));
        }
        "pinx" => {
            return shape
                .xform
                .pin_x
                .is_finite()
                .then(|| format_cell_val(&CellVal::Num(shape.xform.pin_x), format));
        }
        "piny" => {
            return shape
                .xform
                .pin_y
                .is_finite()
                .then(|| format_cell_val(&CellVal::Num(shape.xform.pin_y), format));
        }
        _ => {}
    }

    if let Some(prop_key) = strip_ascii_prefix(trimmed, "Prop.") {
        let key = prop_key.trim();
        if let Some(prop) = find_shape_property(doc, shape, key) {
            if !format.trim().is_empty() {
                if let Ok(n) = prop.value.trim().parse::<f64>() {
                    if n.is_finite() {
                        return Some(format_cell_val(&CellVal::Num(n), format));
                    }
                }
            }
            return Some(prop.value.clone());
        }
        // Only fall through to expression parsing if it contains formula operators/parens;
        // a bare unresolvable `Prop.<Missing>` returns `None` so callers keep `field.cached`.
        if !key.bytes().any(|b| {
            matches!(
                b,
                b'+' | b'-' | b'*' | b'/' | b'^' | b'&' | b'(' | b')' | b'=' | b'<' | b'>' | b',' | b'"'
            )
        }) {
            return None;
        }
    }

    if let Some(user_key) = strip_ascii_prefix(trimmed, "User.") {
        let key = user_key.trim();
        let full_key = format!("User.{key}");
        if let Some(val) = read_shape_cell_direct(doc, shape, &full_key) {
            if !matches!(val, CellVal::Empty) && val.is_finite() {
                return Some(format_cell_val(&val, format));
            }
        }
        if !key.bytes().any(|b| {
            matches!(
                b,
                b'+' | b'-' | b'*' | b'/' | b'^' | b'&' | b'(' | b')' | b'=' | b'<' | b'>' | b',' | b'"'
            )
        }) {
            return None;
        }
    }

    // General ShapeSheet expression evaluation with strict unresolvable-ref guard.
    let expr = parse_formula(trimmed).ok()?;
    let ctx = EvalCtx {
        doc,
        shape_page_idx,
        display_page_idx,
        self_id: shape.id,
        self_shape: Some(shape),
    };
    if let Expr::CellRef(target, ref name) = expr {
        let val = ctx.read_cell(target, name)?;
        if matches!(val, CellVal::Empty) || !val.is_finite() {
            return None;
        }
        return Some(format_cell_val(&val, format));
    }
    let mut fuel = 4_096usize;
    let val = eval_inner(&ctx, &expr, &mut fuel).ok()?.into_cell_val().ok()?;
    if matches!(val, CellVal::Empty) || !val.is_finite() {
        return None;
    }
    Some(format_cell_val(&val, format))
}

/// Evaluates all live `<fld>` text fields on `shape` in the context of `doc.pages[page_idx]`,
/// returning a bounded [`ShapeText`] (`plain_string().len() <= MAX_TEXT_PER_SHAPE`).
///
/// Unresolvable fields cleanly fall back to their cached text; invalid field indices or
/// multi-byte UTF-8 boundaries never panic.
pub fn resolve_shape_fields(doc: &Diagram, page_idx: usize, shape: &Shape) -> ShapeText {
    resolve_shape_fields_in_context(doc, page_idx, page_idx, shape)
}

/// Like [`resolve_shape_fields`], separating the page that owns `shape` (`shape_page_idx`,
/// e.g. a background page) from the foreground page being displayed (`display_page_idx`)
/// so title blocks on background pages resolve the foreground page's number and name.
pub fn resolve_shape_fields_in_context(
    doc: &Diagram,
    shape_page_idx: usize,
    display_page_idx: usize,
    shape: &Shape,
) -> ShapeText {
    let mut out = shape.text.clone();
    let mut resolved_by_ix: HashMap<u32, String> = HashMap::new();

    for (idx, field) in out.fields.iter_mut().enumerate() {
        if idx >= MAX_FIELDS_PER_SHAPE {
            break;
        }
        if let Some(val) = resolve_field_value(
            doc,
            shape_page_idx,
            display_page_idx,
            shape,
            &field.formula,
            &field.format,
        ) {
            let clipped = truncate_utf8_bytes(&val, MAX_TEXT_PER_SHAPE);
            field.cached = clipped.to_string();
        } else if field.cached.len() > MAX_TEXT_PER_SHAPE {
            field.cached = truncate_utf8_bytes(&field.cached, MAX_TEXT_PER_SHAPE).to_string();
        }
        resolved_by_ix.entry(field.ix).or_insert_with(|| field.cached.clone());
    }

    // Replace field spans cleanly while strictly enforcing `MAX_TEXT_PER_SHAPE` across all runs.
    let mut remaining = MAX_TEXT_PER_SHAPE;
    for run in &mut out.runs {
        let (resolved_full, is_resolved_field) = match run.field_ix {
            Some(fix) => match resolved_by_ix.get(&fix) {
                Some(v) => (v.as_str(), true),
                None => (run.text.as_str(), false),
            },
            None => (run.text.as_str(), false),
        };
        let clipped = truncate_utf8_bytes(resolved_full, remaining);
        let was_clipped = clipped.len() < resolved_full.len();
        remaining = remaining.saturating_sub(clipped.len());
        run.text = clipped.to_string();
        if was_clipped || (run.field_ix.is_some() && !is_resolved_field) {
            // Detach `field_ix` on truncated or unresolved/out-of-budget field runs so
            // `ShapeText::plain_string()` and `draw.rs` cannot pull in untruncated
            // `out.fields[MAX_FIELDS_PER_SHAPE..]` cached strings past `MAX_TEXT_PER_SHAPE`.
            run.field_ix = None;
        }
    }
    out
}

/// Refreshes cached `<fld>` values on every shape on `doc.pages[page_idx]` in-place while
/// preserving field formulas, formats, and `run.field_ix` links for round-trip fidelity.
fn refresh_page_fields(doc: &mut Diagram, page_idx: usize) {
    let Some(page) = doc.pages.get(page_idx) else {
        return;
    };
    let shape_ids: Vec<ShapeId> = page
        .shapes
        .iter()
        .filter(|s| !s.text.fields.is_empty())
        .map(|s| s.id)
        .collect();
    if shape_ids.is_empty() {
        return;
    }

    let mut updates: Vec<(ShapeId, Vec<(u32, String)>)> = Vec::with_capacity(shape_ids.len());
    for sid in shape_ids {
        let Some(shape) = doc.pages.get(page_idx).and_then(|p| p.shape(sid)) else {
            continue;
        };
        let mut field_vals = Vec::new();
        for (idx, field) in shape.text.fields.iter().enumerate() {
            if idx >= MAX_FIELDS_PER_SHAPE {
                break;
            }
            if let Some(val) = resolve_field_value(
                doc,
                page_idx,
                page_idx,
                shape,
                &field.formula,
                &field.format,
            ) {
                let clipped = truncate_utf8_bytes(&val, MAX_TEXT_PER_SHAPE).to_string();
                field_vals.push((field.ix, clipped));
            }
        }
        if !field_vals.is_empty() {
            updates.push((sid, field_vals));
        }
    }

    if let Some(page) = doc.pages.get_mut(page_idx) {
        for (sid, field_vals) in updates {
            let Some(shape) = page.shape_mut(sid) else {
                continue;
            };
            let mut by_ix: HashMap<u32, String> = HashMap::with_capacity(field_vals.len());
            for (ix, val) in field_vals {
                if let Some(f) = shape.text.fields.iter_mut().find(|f| f.ix == ix) {
                    f.cached = val.clone();
                }
                by_ix.insert(ix, val);
            }
            let mut remaining = MAX_TEXT_PER_SHAPE;
            for run in &mut shape.text.runs {
                if let Some(fix) = run.field_ix {
                    if let Some(val) = by_ix.get(&fix) {
                        let clipped = truncate_utf8_bytes(val, remaining);
                        run.text = clipped.to_string();
                    }
                }
                remaining = remaining.saturating_sub(run.text.len());
            }
        }
    }
}

/// Applies an evaluated numeric/bool value back to a shape's typed field if `name`
/// is a well-known transform or 1D cell, while keeping its `cells` entry in sync.
fn write_evaluated_cell(page: &mut Page, shape_id: ShapeId, name: &str, val: CellVal) {
    let Some(s) = page.shape_mut(shape_id) else { return };
    if let Some(c) = s.cells.get_mut(name) {
        c.val = val.clone();
        c.err = None;
    }
    if let Some(v) = val.as_f64() {
        match name.to_ascii_lowercase().as_str() {
            "pinx" => s.xform.pin_x = v,
            "piny" => s.xform.pin_y = v,
            "locpinx" => s.xform.loc_pin_x = v,
            "locpiny" => s.xform.loc_pin_y = v,
            "width" => s.xform.width = v,
            "height" => s.xform.height = v,
            "angle" => s.xform.angle = v,
            "beginx" => if let Some(l) = s.line_1d.as_mut() { l.begin_x = v; },
            "beginy" => if let Some(l) = s.line_1d.as_mut() { l.begin_y = v; },
            "endx" => if let Some(l) = s.line_1d.as_mut() { l.end_x = v; },
            "endy" => if let Some(l) = s.line_1d.as_mut() { l.end_y = v; },
            _ => {}
        }
    }
    match name.to_ascii_lowercase().as_str() {
        "flipx" => s.xform.flip_x = val.as_bool(),
        "flipy" => s.xform.flip_y = val.as_bool(),
        _ => {}
    }
}

/// Result of a ShapeSheet recalculation pass.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RecalcStats {
    pub evaluated: usize,
    pub approximate: usize,
    pub cycles: usize,
}

/// Full topological recalculation of all formula cells on `page_idx` (bounded by `MAX_EVAL_STEPS`).
pub fn recalc_page(doc: &mut Diagram, page_idx: usize) -> RecalcStats {
    recalc_internal(doc, page_idx, None)
}

/// Incremental topological recalculation of cells reachable from `dirty` `(ShapeId, cell_name)` seeds.
pub fn recalc_dirty(doc: &mut Diagram, page_idx: usize, dirty: &[(ShapeId, String)]) -> RecalcStats {
    recalc_internal(doc, page_idx, Some(dirty))
}

fn recalc_internal(doc: &mut Diagram, page_idx: usize, seeds: Option<&[(ShapeId, String)]>) -> RecalcStats {
    let mut stats = RecalcStats::default();
    let Some(page) = doc.pages.get(page_idx) else { return stats };

    type Key = (ShapeId, String);
    let mut parsed: HashMap<Key, Expr> = HashMap::new();
    let mut orig_names: HashMap<Key, String> = HashMap::new();
    let mut deps: HashMap<Key, Vec<Key>> = HashMap::new();
    let mut rev: HashMap<Key, Vec<Key>> = HashMap::new();

    for s in &page.shapes {
        for (name, cell) in &s.cells {
            if cell.del {
                continue;
            }
            let Some(ref f) = cell.formula else { continue };
            if f.is_empty() || f.eq_ignore_ascii_case("Inh") || f.eq_ignore_ascii_case("No Formula") {
                continue;
            }
            let key = (s.id, name.to_ascii_lowercase());
            match parse_formula(f) {
                Ok(expr) => {
                    let mut raw_d = Vec::new();
                    collect_deps(&expr, s.id, &mut raw_d);
                    let mut d: Vec<Key> = raw_d
                        .into_iter()
                        .map(|(sid, cname)| (sid, cname.to_ascii_lowercase()))
                        .collect();
                    d.sort();
                    d.dedup();
                    for dep in &d {
                        rev.entry(dep.clone()).or_default().push(key.clone());
                    }
                    deps.insert(key.clone(), d);
                    orig_names.insert(key.clone(), name.clone());
                    parsed.insert(key, expr);
                }
                Err(_) => {
                    stats.approximate += 1;
                }
            }
        }
    }

    // Determine subset of formula nodes to evaluate.
    let active: HashSet<Key> = match seeds {
        None => parsed.keys().cloned().collect(),
        Some(seed_list) => {
            let mut set = HashSet::new();
            let mut q = VecDeque::new();
            for (sid, cname) in seed_list {
                let seed = (*sid, cname.to_ascii_lowercase());
                if parsed.contains_key(&seed) && set.insert(seed.clone()) {
                    q.push_back(seed.clone());
                }
                if let Some(dependents) = rev.get(&seed) {
                    for dep in dependents {
                        if set.insert(dep.clone()) {
                            q.push_back(dep.clone());
                        }
                    }
                }
            }
            while let Some(cur) = q.pop_front() {
                if let Some(dependents) = rev.get(&cur) {
                    for dep in dependents {
                        if set.insert(dep.clone()) {
                            q.push_back(dep.clone());
                        }
                    }
                }
            }
            set
        }
    };

    // Kahn topological sort over `active`.
    let mut indeg: HashMap<Key, usize> = HashMap::with_capacity(active.len());
    for k in &active {
        let deg = deps.get(k).map_or(0, |ds| ds.iter().filter(|d| active.contains(*d) && *d != k).count());
        indeg.insert(k.clone(), deg);
    }
    let mut ready: Vec<Key> = indeg.iter().filter(|(_, &d)| d == 0).map(|(k, _)| k.clone()).collect();
    ready.sort();
    let mut q: VecDeque<Key> = ready.into_iter().collect();
    let mut order: Vec<Key> = Vec::with_capacity(active.len());

    while let Some(k) = q.pop_front() {
        order.push(k.clone());
        if let Some(dependents) = rev.get(&k) {
            for dep in dependents {
                if dep == &k || !active.contains(dep) {
                    continue;
                }
                if let Some(d) = indeg.get_mut(dep) {
                    *d = d.saturating_sub(1);
                    if *d == 0 {
                        q.push_back(dep.clone());
                    }
                }
            }
        }
    }
    if order.len() < active.len() {
        stats.cycles += active.len() - order.len();
    }

    for key in order {
        if stats.evaluated >= MAX_EVAL_STEPS {
            break;
        }
        let Some(expr) = parsed.get(&key) else { continue };
        let orig_name = orig_names.get(&key).map(String::as_str).unwrap_or(&key.1);
        match eval_expr(doc, page_idx, key.0, expr) {
            Ok(val) => {
                if let Some(page) = doc.pages.get_mut(page_idx) {
                    write_evaluated_cell(page, key.0, orig_name, val);
                }
                stats.evaluated += 1;
            }
            Err(_) => {
                stats.approximate += 1;
            }
        }
    }
    refresh_page_fields(doc, page_idx);
    stats
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nurbs_and_polyline_f_attributes() {
        let (xr, yr, pts) = parse_polyline_formula("POLYLINE(0, 0, 0.25, 0.5, 0.75, 1)").unwrap();
        assert!(xr && yr);
        assert_eq!(pts, vec![(0.25, 0.5), (0.75, 1.0)]);

        let (kl, deg, xr, yr, npts) = parse_nurbs_formula("NURBS(1, 3, 0, 0, 0.25, 0.5, 0, 1, 0.75, 0.5, 1, 1)").unwrap();
        assert_eq!((kl, deg, xr, yr), (1.0, 3, true, true));
        assert_eq!(npts.len(), 2);
        // Invalid degree / zero weight rejected.
        assert!(parse_nurbs_formula("NURBS(1, 99, 0, 0, 0.25, 0.5, 0, 1)").is_none());
        assert!(parse_nurbs_formula("NURBS(1, 3, 0, 0, 0.25, 0.5, 0, 0)").is_none());
    }

    #[test]
    fn master_and_three_channel_stylesheet_inheritance_and_cycle_guard() {
        let mut doc = Diagram::new();
        // Cyclic stylesheets must not infinite-loop.
        doc.style_sheets.push(StyleSheet {
            id: 1,
            name: "Base".into(),
            line_style: Some(2),
            fill_style: Some(2),
            text_style: None,
            style: ShapeStyle {
                fill: Some(Fill::Solid(Color::rgb(0x11, 0x22, 0x33))),
                ..Default::default()
            },
            cells: BTreeMap::new(),
        });
        doc.style_sheets.push(StyleSheet {
            id: 2,
            name: "Child".into(),
            line_style: Some(1),
            fill_style: Some(1),
            text_style: None,
            style: ShapeStyle {
                stroke: Some(Stroke { width_pt: 2.5, ..Default::default() }),
                ..Default::default()
            },
            cells: BTreeMap::new(),
        });
        // Master with a subshape inside a group.
        let mut m_sub = Shape::new_rect(101, 0.0, 0.0, 1.0, 1.0);
        m_sub.style.fill = None;
        m_sub.style.stroke = None;
        m_sub.style.fill_style = Some(1);
        m_sub.style.line_style = Some(2);
        m_sub.cells.insert("User.Tag".into(), Cell::str("from-master"));
        let mut m_root = Shape::new_rect(100, 0.0, 0.0, 2.0, 2.0);
        m_root.kind = ShapeKind::Group;
        m_root.children = vec![101];
        doc.masters.push(Master {
            id: 50,
            name: "Card".into(),
            prompt: String::new(),
            unique_id: String::new(),
            master_type: MasterType::Normal,
            shapes: vec![m_root, m_sub],
            root_shapes: vec![100],
            icon_png: None,
        });

        // Subshape instance carries only `master_shape_id` (no `master_id`).
        let mut sub_inst = Shape::new_rect(10, 0.0, 0.0, 1.0, 1.0);
        sub_inst.master_shape_id = Some(101);
        sub_inst.style.fill = None;
        sub_inst.style.stroke = None;
        sub_inst.cells.insert("User.Tag".into(), Cell::inherited());

        let rs = resolve_style(&doc, &sub_inst, Some(50));
        assert_eq!(rs.fill, Fill::Solid(Color::rgb(0x11, 0x22, 0x33)));
        assert_eq!(rs.stroke.width_pt, 2.5);
        assert_eq!(resolve_cell(&doc, &sub_inst, "User.Tag", Some(50)).and_then(|c| c.val.as_str()), Some("from-master"));

        // Del="1" suppresses inherited cell.
        sub_inst.cells.insert("User.Tag".into(), Cell { del: true, ..Cell::str("") });
        assert!(resolve_cell(&doc, &sub_inst, "User.Tag", Some(50)).is_none());
    }

    #[test]
    fn reactive_formulas_and_incremental_equals_full() {
        let mut doc = Diagram::new();
        let mut s1 = Shape::new_rect(10, 1.0, 1.0, 4.0, 2.0);
        s1.cells.insert("LocPinX".into(), Cell::formula(0.0, Unit::In, "GUARD(Width*0.5)"));
        s1.cells.insert("User.Diag".into(), Cell::formula(0.0, Unit::In, "SQRT(Width^2 + Height^2)"));
        let mut s2 = Shape::new_rect(11, 6.0, 1.0, 1.0, 1.0);
        s2.cells.insert("PinX".into(), Cell::formula(0.0, Unit::In, "Sheet.10!PinX + Sheet.10!Width + 25.4 mm"));
        s2.cells.insert("User.Flag".into(), Cell::formula(0.0, Unit::Bool, "IF(PinX > 5, 1, 0)"));
        doc.pages[0].add_shape(s1);
        doc.pages[0].add_shape(s2);

        let st = recalc_page(&mut doc, 0);
        assert_eq!(st.evaluated, 4);
        assert!((doc.pages[0].shape(10).unwrap().xform.loc_pin_x - 2.0).abs() < 1e-9);
        assert!((doc.pages[0].shape(10).unwrap().cells["User.Diag"].val.as_f64().unwrap() - 20f64.sqrt()).abs() < 1e-9);
        // PinX(10) = 3.0, Width(10) = 4.0, + 1.0 in = 8.0
        assert!((doc.pages[0].shape(11).unwrap().xform.pin_x - 8.0).abs() < 1e-9);
        assert_eq!(doc.pages[0].shape(11).unwrap().cells["User.Flag"].val.as_f64(), Some(1.0));

        // Modify shape 10 Width and compare incremental vs full.
        let mut doc_full = doc.clone();
        doc.pages[0].shape_mut(10).unwrap().xform.width = 6.0;
        doc_full.pages[0].shape_mut(10).unwrap().xform.width = 6.0;
        recalc_dirty(&mut doc, 0, &[(10, "Width".into())]);
        recalc_page(&mut doc_full, 0);
        assert_eq!(doc, doc_full);
    }
}
