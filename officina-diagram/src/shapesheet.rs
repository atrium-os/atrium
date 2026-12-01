//! ShapeSheet inheritance resolver, mandatory `NURBS`/`POLYLINE` `F`-attribute
//! parsers, and reactive bounded formula engine
//! (docs/spec/officina-diagram.md §4.3, §5.3).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::f64::consts::PI;

use crate::model::*;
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
        Expr::Call { args, .. } => {
            for a in args {
                collect_deps(a, self_id, out);
            }
        }
        _ => {}
    }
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
            _ => page.cells.get(name).map(|c| c.val.clone()),
        };
    }
    if shape_id == u32::MAX {
        return doc.doc_cells.get(name).map(|c| c.val.clone());
    }
    let s = page.shape(shape_id)?;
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
    if let Some(c) = s.cells.get(name).or_else(|| s.cells.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v)) {
        if !c.del && !matches!(c.val, CellVal::Empty) {
            return Some(c.val.clone());
        }
    }
    if let Some(pname) = name.strip_prefix("Prop.").or_else(|| name.strip_prefix("prop.")) {
        if let Some(p) = s.properties.iter().find(|p| p.name.eq_ignore_ascii_case(pname)) {
            return Some(if let Ok(n) = p.value.trim().parse::<f64>() {
                if n.is_finite() { CellVal::Num(n) } else { CellVal::Str(p.value.clone()) }
            } else {
                CellVal::Str(p.value.clone())
            });
        }
    }
    resolve_cell(doc, s, name, None).map(|c| c.val.clone())
}

/// Evaluates `expr` for `self_id` on `page_idx`.
pub fn eval_expr(doc: &Diagram, page_idx: usize, self_id: ShapeId, expr: &Expr) -> Result<CellVal, FormulaError> {
    let mut fuel = 4_096usize;
    eval_inner(doc, page_idx, self_id, expr, &mut fuel)
}

fn eval_inner(doc: &Diagram, page_idx: usize, self_id: ShapeId, expr: &Expr, fuel: &mut usize) -> Result<CellVal, FormulaError> {
    if *fuel == 0 {
        return Err(FormulaError::BudgetExceeded);
    }
    *fuel -= 1;
    let num = |v: CellVal| -> Result<f64, FormulaError> {
        v.as_f64().filter(|x| x.is_finite()).ok_or(FormulaError::NonFinite)
    };
    match expr {
        Expr::Num(v) => {
            if v.is_finite() { Ok(CellVal::Num(*v)) } else { Err(FormulaError::NonFinite) }
        }
        Expr::Str(s) => Ok(CellVal::Str(s.clone())),
        Expr::Bool(b) => Ok(CellVal::Bool(*b)),
        Expr::CellRef(target, name) => {
            let sid = target.unwrap_or(self_id);
            Ok(read_cell_val(doc, page_idx, sid, name).unwrap_or(CellVal::Num(0.0)))
        }
        Expr::Unary { op, expr } => {
            let v = eval_inner(doc, page_idx, self_id, expr, fuel)?;
            match op {
                UnaryOp::Neg => Ok(CellVal::Num(-num(v)?)),
                UnaryOp::Pos => Ok(CellVal::Num(num(v)?)),
                UnaryOp::Not => Ok(CellVal::Bool(!v.as_bool())),
            }
        }
        Expr::Binary { op, lhs, rhs } => {
            let l = eval_inner(doc, page_idx, self_id, lhs, fuel)?;
            let r = eval_inner(doc, page_idx, self_id, rhs, fuel)?;
            match op {
                BinOp::Concat => {
                    let s1 = val_to_string(&l);
                    let s2 = val_to_string(&r);
                    if s1.len().saturating_add(s2.len()) > MAX_FORMULA_BYTES {
                        return Err(FormulaError::TooLong);
                    }
                    Ok(CellVal::Str(format!("{s1}{s2}")))
                }
                BinOp::Eq => Ok(CellVal::Bool(vals_equal(&l, &r))),
                BinOp::Ne => Ok(CellVal::Bool(!vals_equal(&l, &r))),
                BinOp::Lt => Ok(CellVal::Bool(num(l)? < num(r)?)),
                BinOp::Le => Ok(CellVal::Bool(num(l)? <= num(r)?)),
                BinOp::Gt => Ok(CellVal::Bool(num(l)? > num(r)?)),
                BinOp::Ge => Ok(CellVal::Bool(num(l)? >= num(r)?)),
                BinOp::Add => finite_cell(num(l)? + num(r)?),
                BinOp::Sub => finite_cell(num(l)? - num(r)?),
                BinOp::Mul => finite_cell(num(l)? * num(r)?),
                BinOp::Div => {
                    let d = num(r)?;
                    if d == 0.0 {
                        Err(FormulaError::NonFinite)
                    } else {
                        finite_cell(num(l)? / d)
                    }
                }
                BinOp::Pow => finite_cell(num(l)?.powf(num(r)?)),
            }
        }
        Expr::Call { name, args } => eval_call(doc, page_idx, self_id, name, args, fuel),
    }
}

fn finite_cell(v: f64) -> Result<CellVal, FormulaError> {
    if v.is_finite() { Ok(CellVal::Num(v)) } else { Err(FormulaError::NonFinite) }
}

fn val_to_string(v: &CellVal) -> String {
    match v {
        CellVal::Str(s) => s.clone(),
        CellVal::Num(n) => format!("{n}"),
        CellVal::Bool(b) => if *b { "TRUE".into() } else { "FALSE".into() },
        CellVal::Empty => String::new(),
    }
}

fn vals_equal(a: &CellVal, b: &CellVal) -> bool {
    match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => (x - y).abs() < 1e-12,
        _ => val_to_string(a) == val_to_string(b),
    }
}

fn eval_call(
    doc: &Diagram,
    page_idx: usize,
    self_id: ShapeId,
    name: &str,
    args: &[Expr],
    fuel: &mut usize,
) -> Result<CellVal, FormulaError> {
    let mut ev_num = |i: usize| -> Result<f64, FormulaError> {
        let e = args.get(i).ok_or_else(|| FormulaError::Syntax(format!("{name}: missing arg {i}")))?;
        eval_inner(doc, page_idx, self_id, e, fuel)?.as_f64().filter(|v| v.is_finite()).ok_or(FormulaError::NonFinite)
    };
    match name {
        "GUARD" | "THEMEGUARD" => {
            let e = args.first().ok_or_else(|| FormulaError::Syntax("GUARD requires 1 arg".into()))?;
            eval_inner(doc, page_idx, self_id, e, fuel)
        }
        "SETATREF" => {
            // SETATREF(ref [, setExpr [, ignoreEval]]) -> evaluates ref (or setExpr if present).
            let e = args.first().ok_or_else(|| FormulaError::Syntax("SETATREF requires 1+ args".into()))?;
            eval_inner(doc, page_idx, self_id, e, fuel)
        }
        "SETATREFEXPR" => {
            if let Some(e) = args.first() {
                eval_inner(doc, page_idx, self_id, e, fuel)
            } else {
                Ok(CellVal::Num(0.0))
            }
        }
        "IF" => {
            if args.len() < 3 {
                return Err(FormulaError::Syntax("IF requires 3 args".into()));
            }
            let cond = eval_inner(doc, page_idx, self_id, &args[0], fuel)?.as_bool();
            eval_inner(doc, page_idx, self_id, if cond { &args[1] } else { &args[2] }, fuel)
        }
        "AND" => {
            for a in args {
                if !eval_inner(doc, page_idx, self_id, a, fuel)?.as_bool() {
                    return Ok(CellVal::Bool(false));
                }
            }
            Ok(CellVal::Bool(true))
        }
        "OR" => {
            for a in args {
                if eval_inner(doc, page_idx, self_id, a, fuel)?.as_bool() {
                    return Ok(CellVal::Bool(true));
                }
            }
            Ok(CellVal::Bool(false))
        }
        "NOT" => {
            let e = args.first().ok_or_else(|| FormulaError::Syntax("NOT requires 1 arg".into()))?;
            Ok(CellVal::Bool(!eval_inner(doc, page_idx, self_id, e, fuel)?.as_bool()))
        }
        "MIN" => {
            if args.is_empty() {
                return Err(FormulaError::Syntax("MIN requires 1+ args".into()));
            }
            let mut best = ev_num(0)?;
            for i in 1..args.len() {
                best = best.min(ev_num(i)?);
            }
            finite_cell(best)
        }
        "MAX" => {
            if args.is_empty() {
                return Err(FormulaError::Syntax("MAX requires 1+ args".into()));
            }
            let mut best = ev_num(0)?;
            for i in 1..args.len() {
                best = best.max(ev_num(i)?);
            }
            finite_cell(best)
        }
        "ABS" => finite_cell(ev_num(0)?.abs()),
        "SIGN" => {
            let x = ev_num(0)?;
            finite_cell(if x > 0.0 { 1.0 } else if x < 0.0 { -1.0 } else { 0.0 })
        }
        "SQRT" => {
            let x = ev_num(0)?;
            if x < 0.0 { Err(FormulaError::NonFinite) } else { finite_cell(x.sqrt()) }
        }
        "POW" => finite_cell(ev_num(0)?.powf(ev_num(1)?)),
        "PI" => Ok(CellVal::Num(PI)),
        "SIN" => finite_cell(ev_num(0)?.sin()),
        "COS" => finite_cell(ev_num(0)?.cos()),
        "TAN" => finite_cell(ev_num(0)?.tan()),
        "ASIN" => finite_cell(ev_num(0)?.asin()),
        "ACOS" => finite_cell(ev_num(0)?.acos()),
        "ATAN2" => finite_cell(ev_num(0)?.atan2(ev_num(1)?)),
        "RAD" => finite_cell(ev_num(0)? * (PI / 180.0)),
        "DEG" => finite_cell(ev_num(0)? * (180.0 / PI)),
        "INT" => finite_cell(ev_num(0)?.floor()),
        "FLOOR" => finite_cell(ev_num(0)?.floor()),
        "CEILING" | "CEIL" => finite_cell(ev_num(0)?.ceil()),
        "ROUND" => {
            let x = ev_num(0)?;
            let digits = if args.len() >= 2 { ev_num(1)?.round() as i32 } else { 0 };
            let factor = 10f64.powi(digits.clamp(-12, 12));
            finite_cell((x * factor).round() / factor)
        }
        "MODULUS" => {
            let a = ev_num(0)?;
            let b = ev_num(1)?;
            if b == 0.0 { Err(FormulaError::NonFinite) } else { finite_cell(a.rem_euclid(b)) }
        }
        "BOUND" => {
            let v = ev_num(0)?;
            let lo = ev_num(2)?;
            let hi = ev_num(3)?;
            finite_cell(v.clamp(lo.min(hi), lo.max(hi)))
        }
        "THEMEVAL" => {
            // THEMEVAL("FillColor", default) -> return theme fallback or arg1.
            if let Some(default_arg) = args.get(1) {
                eval_inner(doc, page_idx, self_id, default_arg, fuel)
            } else {
                Ok(CellVal::Num(0.0))
            }
        }
        "RGB" => {
            let r = ev_num(0)?.round().clamp(0.0, 255.0) as u32;
            let g = ev_num(1)?.round().clamp(0.0, 255.0) as u32;
            let b = ev_num(2)?.round().clamp(0.0, 255.0) as u32;
            Ok(CellVal::Num(((r << 16) | (g << 8) | b) as f64))
        }
        "PAR" => {
            // PAR(PNT(x, y)) passes through local point.
            if let Some(a0) = args.first() {
                eval_inner(doc, page_idx, self_id, a0, fuel)
            } else {
                Ok(CellVal::Num(0.0))
            }
        }
        "PNT" | "PNTX" => finite_cell(ev_num(0)?),
        "PNTY" => finite_cell(ev_num(if args.len() > 1 { 1 } else { 0 })?),
        "STRSAME" => {
            let a = val_to_string(&eval_inner(doc, page_idx, self_id, args.first().ok_or_else(|| FormulaError::Syntax("STRSAME".into()))?, fuel)?);
            let b = val_to_string(&eval_inner(doc, page_idx, self_id, args.get(1).ok_or_else(|| FormulaError::Syntax("STRSAME".into()))?, fuel)?);
            let ci = args.get(2).map(|e| eval_inner(doc, page_idx, self_id, e, fuel).map(|v| v.as_bool())).transpose()?.unwrap_or(false);
            Ok(CellVal::Bool(if ci { a.eq_ignore_ascii_case(&b) } else { a == b }))
        }
        "PAGENUMBER" => Ok(CellVal::Num((page_idx + 1) as f64)),
        "PAGECOUNT" => Ok(CellVal::Num(doc.pages.len() as f64)),
        _ => Err(FormulaError::Unsupported(name.to_string())),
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
