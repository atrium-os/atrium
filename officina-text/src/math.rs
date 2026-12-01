//! Mathematical equations: bounded AST, linear-form parser & formatter,
//! layout and painting (docs/spec/officina.md §16.169, §16.174).
//!
//! Equations live in a paragraph as a single `U+FFFC` (`OBJECT_CHAR`) whose
//! `CharAttrs::equation` carries an `Arc<Equation>`. Display equations carry
//! `display: true` (typically in their own centered paragraph) and use display
//! math rules (larger n-ary operators with limits above/below, full-size
//! stacked fractions).

use std::fmt;
use std::sync::Arc;

use crate::layout::{size_lu, Fonts, Glyph};
use crate::model::{CharFormat, PathCmd};
use crate::paint::{GlyphRun, Item, PaintGlyph};
use crate::LU;

/// Maximum AST nesting depth accepted from linear input, native files, OMML, or MathML.
pub const MAX_EQUATION_DEPTH: usize = 64;
/// Maximum total AST nodes in one equation.
pub const MAX_EQUATION_NODES: usize = 2048;
/// Maximum tokens produced by the linear parser.
pub const MAX_EQUATION_TOKENS: usize = 4096;
/// Maximum linear equation string length in bytes.
pub const MAX_EQUATION_LEN: usize = 16_384;
/// Maximum byte length of one math leaf run.
pub const MAX_MATH_TEXT: usize = 1024;
/// Maximum items in one `Row` or `Delim`.
pub const MAX_MATH_GROUP_ITEMS: usize = 512;
/// Maximum rows in a matrix.
pub const MAX_MATRIX_ROWS: usize = 32;
/// Maximum columns in a matrix row.
pub const MAX_MATRIX_COLS: usize = 32;

/// An error returned when parsing or validating a bounded equation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EqParseError {
    Empty,
    TooLong,
    TooManyTokens,
    TooDeep,
    TooManyNodes,
    TooManyItems,
    MatrixTooLarge,
    ControlChar,
    UnexpectedToken(String),
    UnclosedDelimiter(char),
}

impl fmt::Display for EqParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EqParseError::Empty => write!(f, "equation is empty"),
            EqParseError::TooLong => write!(f, "equation exceeds {MAX_EQUATION_LEN} bytes"),
            EqParseError::TooManyTokens => write!(f, "equation exceeds {MAX_EQUATION_TOKENS} tokens"),
            EqParseError::TooDeep => write!(f, "equation nesting exceeds {MAX_EQUATION_DEPTH}"),
            EqParseError::TooManyNodes => write!(f, "equation exceeds {MAX_EQUATION_NODES} nodes"),
            EqParseError::TooManyItems => write!(f, "equation group exceeds {MAX_MATH_GROUP_ITEMS} items"),
            EqParseError::MatrixTooLarge => write!(f, "matrix exceeds {MAX_MATRIX_ROWS}x{MAX_MATRIX_COLS}"),
            EqParseError::ControlChar => write!(f, "equation contains control characters"),
            EqParseError::UnexpectedToken(s) => write!(f, "unexpected token: {s}"),
            EqParseError::UnclosedDelimiter(c) => write!(f, "unclosed delimiter '{c}'"),
        }
    }
}

impl std::error::Error for EqParseError {}

/// Classification of a leaf math run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum MathRunKind {
    /// Identifier (`mi`, italic by default for letters).
    Ident = 0,
    /// Numeric literal (`mn`, upright).
    Number = 1,
    /// Operator or punctuation (`mo`, upright with spacing).
    Op = 2,
    /// Upright text or named function (`mtext`, `m:nor`, `sin`, `lim`).
    Text = 3,
}

/// Kind of accent or over/under bar (`m:acc`, `m:bar`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum AccentKind {
    Hat = 0,
    Bar = 1,
    Tilde = 2,
    Vec = 3,
    Dot = 4,
    DDot = 5,
    UnderBar = 6,
}

impl AccentKind {
    pub fn name(self) -> &'static str {
        match self {
            AccentKind::Hat => "hat",
            AccentKind::Bar => "bar",
            AccentKind::Tilde => "tilde",
            AccentKind::Vec => "vec",
            AccentKind::Dot => "dot",
            AccentKind::DDot => "ddot",
            AccentKind::UnderBar => "underline",
        }
    }

    pub fn from_omml_chr(s: &str) -> Self {
        match s.trim() {
            "^" | "\u{0302}" | "\u{02C6}" => AccentKind::Hat,
            "~" | "\u{0303}" | "\u{02DC}" => AccentKind::Tilde,
            "\u{20D7}" | "\u{2192}" => AccentKind::Vec,
            "\u{0307}" | "." => AccentKind::Dot,
            "\u{0308}" | ".." => AccentKind::DDot,
            "_" | "\u{0304}" | "\u{00AF}" => AccentKind::Bar,
            _ => AccentKind::Hat,
        }
    }

    pub fn omml_chr(self) -> &'static str {
        match self {
            AccentKind::Hat => "\u{0302}",
            AccentKind::Bar | AccentKind::UnderBar => "\u{0304}",
            AccentKind::Tilde => "\u{0303}",
            AccentKind::Vec => "\u{20D7}",
            AccentKind::Dot => "\u{0307}",
            AccentKind::DDot => "\u{0308}",
        }
    }
}

/// One node of a bounded mathematical expression tree.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MathNode {
    Empty,
    Run {
        kind: MathRunKind,
        text: Arc<str>,
    },
    Row(Vec<MathNode>),
    Frac {
        num: Box<MathNode>,
        den: Box<MathNode>,
        bar: bool,
    },
    Sup {
        base: Box<MathNode>,
        sup: Box<MathNode>,
    },
    Sub {
        base: Box<MathNode>,
        sub: Box<MathNode>,
    },
    SubSup {
        base: Box<MathNode>,
        sub: Box<MathNode>,
        sup: Box<MathNode>,
    },
    Root {
        deg: Option<Box<MathNode>>,
        base: Box<MathNode>,
    },
    Delim {
        /// `'\0'` means no opening delimiter.
        open: char,
        /// `'\0'` means no closing delimiter.
        close: char,
        sep: Option<char>,
        items: Vec<MathNode>,
    },
    Nary {
        op: char,
        sub: Option<Box<MathNode>>,
        sup: Option<Box<MathNode>>,
        body: Box<MathNode>,
    },
    Limits {
        base: Box<MathNode>,
        under: Option<Box<MathNode>>,
        over: Option<Box<MathNode>>,
    },
    Accent {
        kind: AccentKind,
        base: Box<MathNode>,
    },
    Matrix {
        rows: Vec<Vec<MathNode>>,
    },
}

/// A complete equation (inline or display).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Equation {
    pub display: bool,
    pub root: MathNode,
}

impl Equation {
    pub fn new(display: bool, root: MathNode) -> Result<Self, EqParseError> {
        let eq = Equation { display, root };
        eq.validate()?;
        Ok(eq)
    }

    /// Validates depth, node count, matrix bounds, and text safety.
    pub fn validate(&self) -> Result<(), EqParseError> {
        let mut nodes = 0usize;
        validate_node(&self.root, 1, &mut nodes)
    }

    /// Parses a linear math string (e.g. `x = (-b ± √(b^2-4ac))/(2a)`).
    pub fn parse_linear(input: &str) -> Result<Self, EqParseError> {
        parse_linear(input, false)
    }

    /// Parses a linear math string with explicit inline/display mode.
    pub fn parse_linear_with(input: &str, display: bool) -> Result<Self, EqParseError> {
        parse_linear(input, display)
    }

    /// Formats the equation AST back into linear form.
    pub fn to_linear(&self) -> String {
        let mut out = String::new();
        format_node(&self.root, &mut out, false);
        out
    }

    /// Plain readable summary text for find/accessibility.
    pub fn plain_text(&self) -> String {
        self.to_linear()
    }
}

fn char_ok(c: char) -> bool {
    c == '\0' || !c.is_control()
}

fn validate_node(node: &MathNode, depth: usize, nodes: &mut usize) -> Result<(), EqParseError> {
    if depth > MAX_EQUATION_DEPTH {
        return Err(EqParseError::TooDeep);
    }
    *nodes += 1;
    if *nodes > MAX_EQUATION_NODES {
        return Err(EqParseError::TooManyNodes);
    }
    match node {
        MathNode::Empty => Ok(()),
        MathNode::Run { text, .. } => {
            if text.len() > MAX_MATH_TEXT {
                return Err(EqParseError::TooLong);
            }
            if text.chars().any(char::is_control) {
                return Err(EqParseError::ControlChar);
            }
            Ok(())
        }
        MathNode::Row(items) => {
            if items.len() > MAX_MATH_GROUP_ITEMS {
                return Err(EqParseError::TooManyItems);
            }
            for item in items {
                validate_node(item, depth + 1, nodes)?;
            }
            Ok(())
        }
        MathNode::Frac { num, den, .. } => {
            validate_node(num, depth + 1, nodes)?;
            validate_node(den, depth + 1, nodes)
        }
        MathNode::Sup { base, sup } => {
            validate_node(base, depth + 1, nodes)?;
            validate_node(sup, depth + 1, nodes)
        }
        MathNode::Sub { base, sub } => {
            validate_node(base, depth + 1, nodes)?;
            validate_node(sub, depth + 1, nodes)
        }
        MathNode::SubSup { base, sub, sup } => {
            validate_node(base, depth + 1, nodes)?;
            validate_node(sub, depth + 1, nodes)?;
            validate_node(sup, depth + 1, nodes)
        }
        MathNode::Root { deg, base } => {
            if let Some(d) = deg {
                validate_node(d, depth + 1, nodes)?;
            }
            validate_node(base, depth + 1, nodes)
        }
        MathNode::Delim { open, close, sep, items } => {
            if !char_ok(*open) || !char_ok(*close) || sep.is_some_and(char::is_control) {
                return Err(EqParseError::ControlChar);
            }
            if items.len() > MAX_MATH_GROUP_ITEMS {
                return Err(EqParseError::TooManyItems);
            }
            for item in items {
                validate_node(item, depth + 1, nodes)?;
            }
            Ok(())
        }
        MathNode::Nary { op, sub, sup, body } => {
            if op.is_control() {
                return Err(EqParseError::ControlChar);
            }
            if let Some(s) = sub {
                validate_node(s, depth + 1, nodes)?;
            }
            if let Some(s) = sup {
                validate_node(s, depth + 1, nodes)?;
            }
            validate_node(body, depth + 1, nodes)
        }
        MathNode::Limits { base, under, over } => {
            validate_node(base, depth + 1, nodes)?;
            if let Some(u) = under {
                validate_node(u, depth + 1, nodes)?;
            }
            if let Some(o) = over {
                validate_node(o, depth + 1, nodes)?;
            }
            Ok(())
        }
        MathNode::Accent { base, .. } => validate_node(base, depth + 1, nodes),
        MathNode::Matrix { rows } => {
            if rows.is_empty() || rows.len() > MAX_MATRIX_ROWS {
                return Err(EqParseError::MatrixTooLarge);
            }
            for row in rows {
                if row.len() > MAX_MATRIX_COLS {
                    return Err(EqParseError::MatrixTooLarge);
                }
                for cell in row {
                    validate_node(cell, depth + 1, nodes)?;
                }
            }
            Ok(())
        }
    }
}

/// Normalizes a sequence of nodes into a single `MathNode` (`Empty` if 0, `n` if 1, `Row` otherwise).
pub fn simplify_row(mut items: Vec<MathNode>) -> MathNode {
    let mut flat = Vec::with_capacity(items.len());
    for item in items.drain(..) {
        match item {
            MathNode::Empty => {}
            MathNode::Row(sub) => flat.extend(sub),
            other => flat.push(other),
        }
    }
    match flat.len() {
        0 => MathNode::Empty,
        1 => flat.into_iter().next().expect("len 1"),
        _ => MathNode::Row(flat),
    }
}

/// Whether `c` is a standard n-ary math operator (`∑`, `∏`, `∫`, etc.).
pub fn is_nary_op(c: char) -> bool {
    matches!(c, '∑' | '∏' | '∐' | '∫' | '∬' | '∭' | '∮' | '∯' | '∰' | '⋃' | '⋂' | '⋁' | '⋀' | '⨁' | '⨂')
}

/// Classifies a plain text leaf into `MathRunKind`.
pub fn classify_run(text: &str) -> MathRunKind {
    let t = text.trim();
    if t.is_empty() {
        return MathRunKind::Text;
    }
    if t.chars().all(|c| c.is_ascii_digit() || c == '.') && t.chars().any(|c| c.is_ascii_digit()) {
        return MathRunKind::Number;
    }
    if is_upright_func(t) {
        return MathRunKind::Text;
    }
    if t.chars().all(is_op_char) {
        return MathRunKind::Op;
    }
    MathRunKind::Ident
}

fn is_upright_func(s: &str) -> bool {
    matches!(
        s,
        "sin" | "cos" | "tan" | "cot" | "sec" | "csc" | "arcsin" | "arccos" | "arctan" | "sinh" | "cosh" | "tanh" | "log" | "ln" | "exp" | "lim" | "sup" | "inf" | "max" | "min" | "arg" | "det" | "dim" | "gcd" | "lcm" | "mod" | "deg" | "ker" | "Pr" | "hom"
    )
}

fn is_op_char(c: char) -> bool {
    matches!(
        c,
        '+' | '-' | '−' | '±' | '∓' | '=' | '≠' | '<' | '>' | '≤' | '≥' | '≈' | '≡' | '∼' | '×' | '·' | '÷' | '∗' | '∘' | '→' | '←' | '↔' | '⇒' | '⇐' | '⇔' | '↦' | '∈' | '∉' | '⊂' | '⊆' | '⊃' | '⊇' | '∪' | '∩' | '∧' | '∨' | '¬' | '∀' | '∃' | '!' | ',' | ';' | ':' | '|' | '‖' | '≪' | '≫' | '∝' | '⊥' | '∥' | '∠' | '△' | '′' | '″'
    )
}

/// Maps a symbol name (without leading `\`) to its Unicode character, if known.
pub fn lookup_symbol(name: &str) -> Option<char> {
    Some(match name {
        "alpha" => 'α',
        "beta" => 'β',
        "gamma" => 'γ',
        "delta" => 'δ',
        "epsilon" | "varepsilon" => 'ε',
        "zeta" => 'ζ',
        "eta" => 'η',
        "theta" | "vartheta" => 'θ',
        "iota" => 'ι',
        "kappa" => 'κ',
        "lambda" => 'λ',
        "mu" => 'μ',
        "nu" => 'ν',
        "xi" => 'ξ',
        "pi" | "varpi" => 'π',
        "rho" | "varrho" => 'ρ',
        "sigma" | "varsigma" => 'σ',
        "tau" => 'τ',
        "upsilon" => 'υ',
        "phi" | "varphi" => 'φ',
        "chi" => 'χ',
        "psi" => 'ψ',
        "omega" => 'ω',
        "Alpha" => 'Α',
        "Beta" => 'Β',
        "Gamma" => 'Γ',
        "Delta" => 'Δ',
        "Epsilon" => 'Ε',
        "Zeta" => 'Ζ',
        "Eta" => 'Η',
        "Theta" => 'Θ',
        "Iota" => 'Ι',
        "Kappa" => 'Κ',
        "Lambda" => 'Λ',
        "Mu" => 'Μ',
        "Nu" => 'Ν',
        "Xi" => 'Ξ',
        "Pi" => 'Π',
        "Rho" => 'Ρ',
        "Sigma" => 'Σ',
        "Tau" => 'Τ',
        "Upsilon" => 'Υ',
        "Phi" => 'Φ',
        "Chi" => 'Χ',
        "Psi" => 'Ψ',
        "Omega" => 'Ω',
        "infty" | "infinity" => '∞',
        "partial" => '∂',
        "nabla" => '∇',
        "pm" => '±',
        "mp" => '∓',
        "times" => '×',
        "cdot" => '·',
        "div" => '÷',
        "neq" | "ne" => '≠',
        "leq" | "le" => '≤',
        "geq" | "ge" => '≥',
        "approx" => '≈',
        "equiv" => '≡',
        "sim" => '∼',
        "propto" => '∝',
        "to" | "rightarrow" => '→',
        "leftarrow" => '←',
        "leftrightarrow" => '↔',
        "Rightarrow" | "implies" => '⇒',
        "Leftarrow" => '⇐',
        "Leftrightarrow" | "iff" => '⇔',
        "mapsto" => '↦',
        "forall" => '∀',
        "exists" => '∃',
        "neg" | "lnot" => '¬',
        "land" | "wedge" => '∧',
        "lor" | "vee" => '∨',
        "subset" => '⊂',
        "subseteq" => '⊆',
        "supset" => '⊃',
        "supseteq" => '⊇',
        "cup" => '∪',
        "cap" => '∩',
        "notin" => '∉',
        "ll" => '≪',
        "gg" => '≫',
        "perp" => '⊥',
        "parallel" => '∥',
        "angle" => '∠',
        "degree" | "deg" => '°',
        "prime" => '′',
        "cdots" | "ldots" => '…',
        "sqrt" => '√',
        "sum" => '∑',
        "prod" => '∏',
        "int" => '∫',
        "iint" => '∬',
        "iiint" => '∭',
        "oint" => '∮',
        "bigcup" => '⋃',
        "bigcap" => '⋂',
        "hbar" => 'ℏ',
        "ell" => 'ℓ',
        "Re" => 'ℜ',
        "Im" => 'ℑ',
        "aleph" => 'ℵ',
        "emptyset" => '∅',
        _ => return None,
    })
}

// ---------- Linear-form tokenizer & parser ----------

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    Num(String),
    Ident(String),
    Text(String),
    Op(char),
    Cmd(String),
    Caret,
    Under,
    Slash,
    LParen,
    RParen,
    LBrack,
    RBrack,
    LBrace,
    RBrace,
    Comma,
    Semi,
    Bar,
    Sqrt,
    Nary(char),
}

fn tokenize(input: &str) -> Result<Vec<Tok>, EqParseError> {
    if input.len() > MAX_EQUATION_LEN {
        return Err(EqParseError::TooLong);
    }
    if input.chars().any(|c| c.is_control() && !matches!(c, ' ' | '\t' | '\n' | '\r')) {
        return Err(EqParseError::ControlChar);
    }
    let mut out = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0usize;
    let push = |out: &mut Vec<Tok>, t: Tok| -> Result<(), EqParseError> {
        if out.len() >= MAX_EQUATION_TOKENS {
            return Err(EqParseError::TooManyTokens);
        }
        out.push(t);
        Ok(())
    };
    while i < input.len() {
        let rest = &input[i..];
        let ch = rest.chars().next().expect("i < len");
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        // Multi-char ASCII operators.
        if rest.starts_with("<->") {
            push(&mut out, Tok::Op('↔'))?;
            i += 3;
            continue;
        }
        if rest.starts_with("...") {
            push(&mut out, Tok::Op('…'))?;
            i += 3;
            continue;
        }
        let two = bytes.get(i..i + 2);
        if let Some(op) = match two {
            Some(b"+-") => Some('±'),
            Some(b"-+") => Some('∓'),
            Some(b"!=") => Some('≠'),
            Some(b"<=") => Some('≤'),
            Some(b">=") => Some('≥'),
            Some(b"->") => Some('→'),
            Some(b"<-") => Some('←'),
            Some(b"=>") => Some('⇒'),
            Some(b"==") => Some('≡'),
            Some(b"~=") => Some('≈'),
            Some(b"<<") => Some('≪'),
            Some(b">>") => Some('≫'),
            Some(b"||") => Some('‖'),
            _ => None,
        } {
            push(&mut out, Tok::Op(op))?;
            i += 2;
            continue;
        }
        match ch {
            '^' => {
                push(&mut out, Tok::Caret)?;
                i += 1;
            }
            '_' => {
                push(&mut out, Tok::Under)?;
                i += 1;
            }
            '/' => {
                push(&mut out, Tok::Slash)?;
                i += 1;
            }
            '(' => {
                push(&mut out, Tok::LParen)?;
                i += 1;
            }
            ')' => {
                push(&mut out, Tok::RParen)?;
                i += 1;
            }
            '[' => {
                push(&mut out, Tok::LBrack)?;
                i += 1;
            }
            ']' => {
                push(&mut out, Tok::RBrack)?;
                i += 1;
            }
            '{' => {
                push(&mut out, Tok::LBrace)?;
                i += 1;
            }
            '}' => {
                push(&mut out, Tok::RBrace)?;
                i += 1;
            }
            ',' => {
                push(&mut out, Tok::Comma)?;
                i += 1;
            }
            ';' => {
                push(&mut out, Tok::Semi)?;
                i += 1;
            }
            '|' => {
                push(&mut out, Tok::Bar)?;
                i += 1;
            }
            '√' => {
                push(&mut out, Tok::Sqrt)?;
                i += ch.len_utf8();
            }
            c if is_nary_op(c) => {
                push(&mut out, Tok::Nary(c))?;
                i += c.len_utf8();
            }
            '"' => {
                i += 1;
                let start = i;
                while i < input.len() && !input[i..].starts_with('"') {
                    let c = input[i..].chars().next().expect("i < len");
                    i += c.len_utf8();
                }
                let s = &input[start..i];
                if i < input.len() {
                    i += 1;
                }
                if s.len() > MAX_MATH_TEXT {
                    return Err(EqParseError::TooLong);
                }
                push(&mut out, Tok::Text(s.to_string()))?;
            }
            '\\' => {
                i += 1;
                let rest = &input[i..];
                if let Some(c) = rest.chars().next() {
                    if matches!(c, '{' | '}' | '|' | '\\') {
                        push(&mut out, Tok::Op(c))?;
                        i += c.len_utf8();
                        continue;
                    }
                    let mut end = 0usize;
                    for (off, ch) in rest.char_indices() {
                        if ch.is_ascii_alphabetic() {
                            end = off + ch.len_utf8();
                        } else {
                            break;
                        }
                    }
                    if end == 0 {
                        return Err(EqParseError::UnexpectedToken("\\".into()));
                    }
                    let name = &rest[..end];
                    i += end;
                    push_word_or_cmd(&mut out, name, true)?;
                } else {
                    return Err(EqParseError::UnexpectedToken("\\".into()));
                }
            }
            c if c.is_ascii_digit() => {
                let start = i;
                let mut saw_dot = false;
                while i < input.len() {
                    let b = bytes[i];
                    if b.is_ascii_digit() {
                        i += 1;
                    } else if b == b'.' && !saw_dot && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
                        saw_dot = true;
                        i += 1;
                    } else {
                        break;
                    }
                }
                let s = &input[start..i];
                if s.len() > MAX_MATH_TEXT {
                    return Err(EqParseError::TooLong);
                }
                push(&mut out, Tok::Num(s.to_string()))?;
            }
            c if c.is_ascii_alphabetic() => {
                let start = i;
                while i < input.len() && bytes[i].is_ascii_alphabetic() {
                    i += 1;
                }
                let word = &input[start..i];
                if word.len() > MAX_MATH_TEXT {
                    return Err(EqParseError::TooLong);
                }
                push_word_or_cmd(&mut out, word, false)?;
            }
            c if is_op_char(c) || matches!(c, '*' | '−' | '.') => {
                push(&mut out, Tok::Op(if c == '−' { '-' } else { c }))?;
                i += ch.len_utf8();
            }
            c => {
                // Greek letters, math symbols, or single identifier character.
                if is_op_char(c) {
                    push(&mut out, Tok::Op(c))?;
                } else {
                    push(&mut out, Tok::Ident(c.to_string()))?;
                }
                i += c.len_utf8();
            }
        }
    }
    Ok(out)
}

fn push_word_or_cmd(out: &mut Vec<Tok>, word: &str, escaped: bool) -> Result<(), EqParseError> {
    if out.len() >= MAX_EQUATION_TOKENS {
        return Err(EqParseError::TooManyTokens);
    }
    let tok = match word {
        "sqrt" => Tok::Sqrt,
        "root" | "frac" | "binom" | "matrix" | "hat" | "bar" | "overline" | "underline" | "vec" | "tilde" | "dot" | "ddot" | "abs" => Tok::Cmd(word.to_string()),
        "sum" => Tok::Nary('∑'),
        "prod" => Tok::Nary('∏'),
        "int" => Tok::Nary('∫'),
        "iint" => Tok::Nary('∬'),
        "oint" => Tok::Nary('∮'),
        "bigcup" => Tok::Nary('⋃'),
        "bigcap" => Tok::Nary('⋂'),
        _ if is_upright_func(word) => Tok::Text(word.to_string()),
        _ if word == "in" && escaped => Tok::Op('∈'),
        _ => match lookup_symbol(word) {
            Some(c) if escaped || word != "deg" => {
                if is_op_char(c) {
                    Tok::Op(c)
                } else {
                    Tok::Ident(c.to_string())
                }
            }
            _ => Tok::Ident(word.to_string()),
        },
    };
    out.push(tok);
    Ok(())
}

struct Parser<'a> {
    toks: &'a [Tok],
    pos: usize,
    nodes: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn next(&mut self) -> Option<Tok> {
        let t = self.toks.get(self.pos)?.clone();
        self.pos += 1;
        Some(t)
    }

    fn bump(&mut self) -> Result<(), EqParseError> {
        self.nodes += 1;
        if self.nodes > MAX_EQUATION_NODES {
            return Err(EqParseError::TooManyNodes);
        }
        Ok(())
    }

    fn check_depth(&self, depth: usize) -> Result<(), EqParseError> {
        if depth > MAX_EQUATION_DEPTH {
            return Err(EqParseError::TooDeep);
        }
        Ok(())
    }

    /// Parses until one of the stop tokens (`)`, `]`, `}`, `,`, `;`, or matching `|`).
    fn parse_expr(&mut self, depth: usize, stop_on_bar: bool) -> Result<MathNode, EqParseError> {
        self.check_depth(depth)?;
        let mut items = Vec::new();
        while let Some(t) = self.peek() {
            match t {
                Tok::RParen | Tok::RBrack | Tok::RBrace | Tok::Comma | Tok::Semi => break,
                Tok::Bar if stop_on_bar => break,
                _ => {
                    if items.len() >= MAX_MATH_GROUP_ITEMS {
                        return Err(EqParseError::TooManyItems);
                    }
                    items.push(self.parse_frac(depth + 1, stop_on_bar)?);
                }
            }
        }
        self.bump()?;
        Ok(simplify_row(items))
    }

    fn parse_frac(&mut self, depth: usize, stop_on_bar: bool) -> Result<MathNode, EqParseError> {
        self.check_depth(depth)?;
        let mut node = self.parse_script(depth + 1, stop_on_bar)?;
        while matches!(self.peek(), Some(Tok::Slash)) {
            self.next();
            let den = self.parse_script(depth + 1, stop_on_bar)?;
            self.bump()?;
            node = MathNode::Frac {
                num: Box::new(unwrap_group_parens(node)),
                den: Box::new(unwrap_group_parens(den)),
                bar: true,
            };
        }
        Ok(node)
    }

    fn parse_script(&mut self, depth: usize, stop_on_bar: bool) -> Result<MathNode, EqParseError> {
        self.check_depth(depth)?;
        let mut node = self.parse_atom(depth + 1, stop_on_bar)?;
        loop {
            match self.peek() {
                Some(Tok::Caret) => {
                    self.next();
                    let sup = self.parse_script_arg(depth + 1, stop_on_bar)?;
                    self.bump()?;
                    node = match node {
                        MathNode::Sub { base, sub } => MathNode::SubSup { base, sub, sup: Box::new(sup) },
                        other => MathNode::Sup { base: Box::new(other), sup: Box::new(sup) },
                    };
                }
                Some(Tok::Under) => {
                    self.next();
                    let sub = self.parse_script_arg(depth + 1, stop_on_bar)?;
                    self.bump()?;
                    node = match node {
                        MathNode::Sup { base, sup } => MathNode::SubSup { base, sub: Box::new(sub), sup },
                        other => MathNode::Sub { base: Box::new(other), sub: Box::new(sub) },
                    };
                }
                _ => break,
            }
        }
        Ok(node)
    }

    fn parse_script_arg(&mut self, depth: usize, stop_on_bar: bool) -> Result<MathNode, EqParseError> {
        self.check_depth(depth)?;
        match self.peek() {
            Some(Tok::LBrace) => {
                self.next();
                let inner = self.parse_expr(depth + 1, false)?;
                if !matches!(self.next(), Some(Tok::RBrace)) {
                    return Err(EqParseError::UnclosedDelimiter('{'));
                }
                Ok(inner)
            }
            Some(Tok::LParen) => {
                let atom = self.parse_atom(depth + 1, stop_on_bar)?;
                Ok(unwrap_group_parens(atom))
            }
            _ => self.parse_atom(depth + 1, stop_on_bar),
        }
    }

    fn parse_atom(&mut self, depth: usize, stop_on_bar: bool) -> Result<MathNode, EqParseError> {
        self.check_depth(depth)?;
        let Some(tok) = self.next() else {
            return Err(EqParseError::UnexpectedToken("end of input".into()));
        };
        self.bump()?;
        match tok {
            Tok::Num(s) => Ok(MathNode::Run { kind: MathRunKind::Number, text: Arc::from(s) }),
            Tok::Ident(s) => Ok(MathNode::Run { kind: MathRunKind::Ident, text: Arc::from(s) }),
            Tok::Op(c) => Ok(MathNode::Run { kind: MathRunKind::Op, text: Arc::from(c.to_string()) }),
            Tok::Text(s) => {
                if matches!(self.peek(), Some(Tok::Under | Tok::Caret)) && is_limit_func(&s) {
                    let base = MathNode::Run { kind: MathRunKind::Text, text: Arc::from(s) };
                    let (under, over) = self.parse_limits_pair(depth + 1, stop_on_bar)?;
                    return Ok(MathNode::Limits {
                        base: Box::new(base),
                        under: under.map(Box::new),
                        over: over.map(Box::new),
                    });
                }
                Ok(MathNode::Run { kind: MathRunKind::Text, text: Arc::from(s) })
            }
            Tok::Sqrt => {
                let base = self.parse_script_arg(depth + 1, stop_on_bar)?;
                Ok(MathNode::Root { deg: None, base: Box::new(base) })
            }
            Tok::Nary(op) => {
                let (sub, sup) = self.parse_limits_pair(depth + 1, stop_on_bar)?;
                let body = self.parse_nary_body(depth + 1, stop_on_bar)?;
                Ok(MathNode::Nary {
                    op,
                    sub: sub.map(Box::new),
                    sup: sup.map(Box::new),
                    body: Box::new(body),
                })
            }
            Tok::Cmd(cmd) => self.parse_cmd(&cmd, depth + 1, stop_on_bar),
            Tok::LParen => self.parse_delim('(', ')', Tok::RParen, depth + 1),
            Tok::LBrack => self.parse_delim('[', ']', Tok::RBrack, depth + 1),
            Tok::LBrace => {
                let inner = self.parse_delim('{', '}', Tok::RBrace, depth + 1)?;
                Ok(inner)
            }
            Tok::Bar => {
                if !stop_on_bar && self.has_closing_bar() {
                    let inner = self.parse_expr(depth + 1, true)?;
                    if !matches!(self.next(), Some(Tok::Bar)) {
                        return Err(EqParseError::UnclosedDelimiter('|'));
                    }
                    Ok(MathNode::Delim { open: '|', close: '|', sep: None, items: vec![inner] })
                } else {
                    Ok(MathNode::Run { kind: MathRunKind::Op, text: Arc::from("|") })
                }
            }
            other => Err(EqParseError::UnexpectedToken(format!("{other:?}"))),
        }
    }

    fn has_closing_bar(&self) -> bool {
        let mut paren = 0i32;
        let mut brack = 0i32;
        let mut brace = 0i32;
        for t in &self.toks[self.pos..] {
            match t {
                Tok::LParen => paren += 1,
                Tok::RParen => {
                    if paren == 0 {
                        return false;
                    }
                    paren -= 1;
                }
                Tok::LBrack => brack += 1,
                Tok::RBrack => {
                    if brack == 0 {
                        return false;
                    }
                    brack -= 1;
                }
                Tok::LBrace => brace += 1,
                Tok::RBrace => {
                    if brace == 0 {
                        return false;
                    }
                    brace -= 1;
                }
                Tok::Bar if paren == 0 && brack == 0 && brace == 0 => return true,
                _ => {}
            }
        }
        false
    }

    fn parse_limits_pair(&mut self, depth: usize, stop_on_bar: bool) -> Result<(Option<MathNode>, Option<MathNode>), EqParseError> {
        let mut sub = None;
        let mut sup = None;
        for _ in 0..2 {
            match self.peek() {
                Some(Tok::Under) if sub.is_none() => {
                    self.next();
                    sub = Some(self.parse_script_arg(depth, stop_on_bar)?);
                }
                Some(Tok::Caret) if sup.is_none() => {
                    self.next();
                    sup = Some(self.parse_script_arg(depth, stop_on_bar)?);
                }
                _ => break,
            }
        }
        Ok((sub, sup))
    }

    fn parse_nary_body(&mut self, depth: usize, stop_on_bar: bool) -> Result<MathNode, EqParseError> {
        self.check_depth(depth)?;
        let mut items = Vec::new();
        while let Some(t) = self.peek() {
            match t {
                Tok::RParen | Tok::RBrack | Tok::RBrace | Tok::Comma | Tok::Semi => break,
                Tok::Bar if stop_on_bar => break,
                Tok::Op(c) if matches!(c, '+' | '-' | '±' | '∓' | '=' | '≠' | '<' | '>' | '≤' | '≥' | '≈' | '≡' | '→' | '⇒') => break,
                _ => {
                    if items.len() >= MAX_MATH_GROUP_ITEMS {
                        return Err(EqParseError::TooManyItems);
                    }
                    items.push(self.parse_frac(depth + 1, stop_on_bar)?);
                }
            }
        }
        self.bump()?;
        Ok(simplify_row(items))
    }

    fn parse_delim(&mut self, open: char, close: char, end: Tok, depth: usize) -> Result<MathNode, EqParseError> {
        self.check_depth(depth)?;
        let mut rows: Vec<Vec<MathNode>> = vec![Vec::new()];
        let mut saw_semi = false;
        if self.peek() != Some(&end) {
            loop {
                let cell = self.parse_expr(depth + 1, false)?;
                let last_row = rows.last_mut().expect("non-empty");
                if last_row.len() >= MAX_MATRIX_COLS && saw_semi {
                    return Err(EqParseError::MatrixTooLarge);
                }
                last_row.push(cell);
                match self.peek() {
                    Some(Tok::Comma) => {
                        self.next();
                        if rows.last().expect("non-empty").len() >= MAX_MATH_GROUP_ITEMS {
                            return Err(EqParseError::TooManyItems);
                        }
                    }
                    Some(Tok::Semi) => {
                        self.next();
                        saw_semi = true;
                        if rows.len() >= MAX_MATRIX_ROWS {
                            return Err(EqParseError::MatrixTooLarge);
                        }
                        rows.push(Vec::new());
                    }
                    _ => break,
                }
            }
        }
        if self.next().as_ref() != Some(&end) {
            return Err(EqParseError::UnclosedDelimiter(open));
        }
        self.bump()?;
        if saw_semi {
            if rows.iter().any(|r| r.len() > MAX_MATRIX_COLS) {
                return Err(EqParseError::MatrixTooLarge);
            }
            return Ok(MathNode::Delim {
                open,
                close,
                sep: None,
                items: vec![MathNode::Matrix { rows }],
            });
        }
        let items = rows.into_iter().next().unwrap_or_default();
        let sep = if items.len() > 1 { Some(',') } else { None };
        Ok(MathNode::Delim { open, close, sep, items })
    }

    fn parse_cmd(&mut self, cmd: &str, depth: usize, stop_on_bar: bool) -> Result<MathNode, EqParseError> {
        self.check_depth(depth)?;
        match cmd {
            "frac" | "binom" => {
                let (a, b) = self.parse_two_args(depth + 1)?;
                Ok(if cmd == "frac" {
                    MathNode::Frac { num: Box::new(a), den: Box::new(b), bar: true }
                } else {
                    MathNode::Delim {
                        open: '(',
                        close: ')',
                        sep: None,
                        items: vec![MathNode::Frac { num: Box::new(a), den: Box::new(b), bar: false }],
                    }
                })
            }
            "root" => {
                let (deg, base) = self.parse_two_args(depth + 1)?;
                Ok(MathNode::Root { deg: Some(Box::new(deg)), base: Box::new(base) })
            }
            "matrix" => {
                let expect_paren = matches!(self.peek(), Some(Tok::LParen | Tok::LBrace));
                if !expect_paren {
                    return Err(EqParseError::UnexpectedToken("matrix requires (...)".into()));
                }
                let end = if matches!(self.next(), Some(Tok::LParen)) { Tok::RParen } else { Tok::RBrace };
                let open = if end == Tok::RParen { '(' } else { '{' };
                let mut rows: Vec<Vec<MathNode>> = vec![Vec::new()];
                if self.peek() != Some(&end) {
                    loop {
                        let cell = self.parse_expr(depth + 1, false)?;
                        let last = rows.last_mut().expect("row");
                        if last.len() >= MAX_MATRIX_COLS {
                            return Err(EqParseError::MatrixTooLarge);
                        }
                        last.push(cell);
                        match self.peek() {
                            Some(Tok::Comma) => {
                                self.next();
                            }
                            Some(Tok::Semi) => {
                                self.next();
                                if rows.len() >= MAX_MATRIX_ROWS {
                                    return Err(EqParseError::MatrixTooLarge);
                                }
                                rows.push(Vec::new());
                            }
                            _ => break,
                        }
                    }
                }
                if self.next().as_ref() != Some(&end) {
                    return Err(EqParseError::UnclosedDelimiter(open));
                }
                Ok(MathNode::Matrix { rows })
            }
            "abs" => {
                let arg = self.parse_one_arg(depth + 1, stop_on_bar)?;
                Ok(MathNode::Delim { open: '|', close: '|', sep: None, items: vec![arg] })
            }
            "hat" | "bar" | "overline" | "underline" | "vec" | "tilde" | "dot" | "ddot" => {
                let kind = match cmd {
                    "hat" => AccentKind::Hat,
                    "bar" | "overline" => AccentKind::Bar,
                    "underline" => AccentKind::UnderBar,
                    "vec" => AccentKind::Vec,
                    "tilde" => AccentKind::Tilde,
                    "dot" => AccentKind::Dot,
                    "ddot" => AccentKind::DDot,
                    _ => AccentKind::Hat,
                };
                let base = self.parse_one_arg(depth + 1, stop_on_bar)?;
                Ok(MathNode::Accent { kind, base: Box::new(base) })
            }
            _ => Err(EqParseError::UnexpectedToken(cmd.to_string())),
        }
    }

    fn parse_one_arg(&mut self, depth: usize, stop_on_bar: bool) -> Result<MathNode, EqParseError> {
        self.check_depth(depth)?;
        match self.peek() {
            Some(Tok::LParen) => {
                self.next();
                let inner = self.parse_expr(depth + 1, false)?;
                if !matches!(self.next(), Some(Tok::RParen)) {
                    return Err(EqParseError::UnclosedDelimiter('('));
                }
                Ok(inner)
            }
            Some(Tok::LBrace) => {
                self.next();
                let inner = self.parse_expr(depth + 1, false)?;
                if !matches!(self.next(), Some(Tok::RBrace)) {
                    return Err(EqParseError::UnclosedDelimiter('{'));
                }
                Ok(inner)
            }
            _ => self.parse_atom(depth + 1, stop_on_bar),
        }
    }

    fn parse_two_args(&mut self, depth: usize) -> Result<(MathNode, MathNode), EqParseError> {
        self.check_depth(depth)?;
        match self.peek() {
            Some(Tok::LParen) => {
                self.next();
                let a = self.parse_expr(depth + 1, false)?;
                if !matches!(self.next(), Some(Tok::Comma)) {
                    return Err(EqParseError::UnexpectedToken("expected ','".into()));
                }
                let b = self.parse_expr(depth + 1, false)?;
                if !matches!(self.next(), Some(Tok::RParen)) {
                    return Err(EqParseError::UnclosedDelimiter('('));
                }
                Ok((a, b))
            }
            Some(Tok::LBrace) => {
                // LaTeX-style \frac{a}{b}
                let a = self.parse_one_arg(depth + 1, false)?;
                let b = self.parse_one_arg(depth + 1, false)?;
                Ok((a, b))
            }
            _ => Err(EqParseError::UnexpectedToken("expected '(a, b)' or '{a}{b}'".into())),
        }
    }
}

fn is_limit_func(s: &str) -> bool {
    matches!(s, "lim" | "sup" | "inf" | "max" | "min")
}

fn unwrap_group_parens(node: MathNode) -> MathNode {
    match node {
        MathNode::Delim { open: '(', close: ')', sep: None, mut items } if items.len() == 1 => items.pop().expect("len 1"),
        other => other,
    }
}

fn parse_linear(input: &str, display: bool) -> Result<Equation, EqParseError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(EqParseError::Empty);
    }
    let toks = tokenize(trimmed)?;
    if toks.is_empty() {
        return Err(EqParseError::Empty);
    }
    let mut p = Parser { toks: &toks, pos: 0, nodes: 0 };
    let root = p.parse_expr(1, false)?;
    if let Some(leftover) = p.peek() {
        return Err(EqParseError::UnexpectedToken(format!("{leftover:?}")));
    }
    Equation::new(display, root)
}

// ---------- Linear-form formatter ----------

fn is_simple_atom(n: &MathNode) -> bool {
    match n {
        MathNode::Empty => true,
        MathNode::Run { kind, text } => {
            (*kind != MathRunKind::Op || matches!(text.as_ref(), "∞" | "′" | "°"))
                && !text.chars().any(char::is_whitespace)
        }
        MathNode::Delim { .. } | MathNode::Root { .. } | MathNode::Accent { .. } | MathNode::Matrix { .. } => true,
        _ => false,
    }
}

fn format_grouped(n: &MathNode, out: &mut String) {
    if is_simple_atom(n) {
        format_node(n, out, false);
    } else {
        out.push('(');
        format_node(n, out, false);
        out.push(')');
    }
}

fn format_node(node: &MathNode, out: &mut String, _parent_row: bool) {
    match node {
        MathNode::Empty => {}
        MathNode::Run { kind, text } => {
            if *kind == MathRunKind::Text && !is_upright_func(text) && text.contains(' ') {
                out.push('"');
                out.push_str(text);
                out.push('"');
            } else {
                out.push_str(text);
            }
        }
        MathNode::Row(items) => {
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    let prev = &items[i - 1];
                    let prev_is_op = matches!(prev, MathNode::Run { kind: MathRunKind::Op, .. });
                    let cur_is_op = matches!(item, MathNode::Run { kind: MathRunKind::Op, .. });
                    let prev_unary_sign = prev_is_op && (i == 1 || matches!(items[i - 2], MathNode::Run { kind: MathRunKind::Op, .. }));
                    let cur_is_delim_open = matches!(item, MathNode::Delim { .. });
                    let prev_is_func = matches!(prev, MathNode::Run { kind: MathRunKind::Text, text } if is_upright_func(text));
                    let prev_is_lim = matches!(prev, MathNode::Nary { .. } | MathNode::Limits { .. });
                    if (prev_is_op && !prev_unary_sign) || (cur_is_op && !matches!(item, MathNode::Run { text, .. } if text.as_ref() == "′")) || (prev_is_func && !cur_is_delim_open) || prev_is_lim {
                        out.push(' ');
                    }
                }
                format_node(item, out, true);
            }
        }
        MathNode::Frac { num, den, bar } => {
            if *bar {
                format_grouped(num, out);
                out.push('/');
                format_grouped(den, out);
            } else {
                out.push_str("binom(");
                format_node(num, out, false);
                out.push_str(", ");
                format_node(den, out, false);
                out.push(')');
            }
        }
        MathNode::Sup { base, sup } => {
            format_grouped(base, out);
            out.push('^');
            format_grouped(sup, out);
        }
        MathNode::Sub { base, sub } => {
            format_grouped(base, out);
            out.push('_');
            format_grouped(sub, out);
        }
        MathNode::SubSup { base, sub, sup } => {
            format_grouped(base, out);
            out.push('_');
            format_grouped(sub, out);
            out.push('^');
            format_grouped(sup, out);
        }
        MathNode::Root { deg: None, base } => {
            out.push('√');
            let single = matches!(base.as_ref(), MathNode::Run { text, .. } if text.chars().count() == 1);
            if single {
                format_node(base, out, false);
            } else {
                out.push('(');
                format_node(base, out, false);
                out.push(')');
            }
        }
        MathNode::Root { deg: Some(deg), base } => {
            out.push_str("root(");
            format_node(deg, out, false);
            out.push_str(", ");
            format_node(base, out, false);
            out.push(')');
        }
        MathNode::Delim { open, close, sep, items } => {
            if *open != '\0' {
                out.push(*open);
            }
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(sep.unwrap_or(','));
                    out.push(' ');
                }
                format_node(item, out, false);
            }
            if *close != '\0' {
                out.push(*close);
            }
        }
        MathNode::Nary { op, sub, sup, body } => {
            out.push(*op);
            if let Some(s) = sub {
                out.push('_');
                format_grouped(s, out);
            }
            if let Some(s) = sup {
                out.push('^');
                format_grouped(s, out);
            }
            if !matches!(body.as_ref(), MathNode::Empty) {
                out.push(' ');
                format_node(body, out, false);
            }
        }
        MathNode::Limits { base, under, over } => {
            format_grouped(base, out);
            if let Some(u) = under {
                out.push('_');
                format_grouped(u, out);
            }
            if let Some(o) = over {
                out.push('^');
                format_grouped(o, out);
            }
        }
        MathNode::Accent { kind, base } => {
            out.push_str(kind.name());
            out.push('(');
            format_node(base, out, false);
            out.push(')');
        }
        MathNode::Matrix { rows } => {
            out.push_str("matrix(");
            format_matrix_rows(rows, out);
            out.push(')');
        }
    }
}

fn format_matrix_rows(rows: &[Vec<MathNode>], out: &mut String) {
    for (r, row) in rows.iter().enumerate() {
        if r > 0 {
            out.push_str("; ");
        }
        for (c, cell) in row.iter().enumerate() {
            if c > 0 {
                out.push_str(", ");
            }
            format_node(cell, out, false);
        }
    }
}

// ---------- Equation Layout & Painting ----------

/// One primitive drawn inside a laid-out equation box, relative to `(0, 0)` on
/// the equation's baseline (`x` right, `y` down).
#[derive(Debug, Clone, PartialEq)]
pub enum EqDraw {
    Glyphs {
        face: u16,
        size: i64,
        color: u32,
        x: i64,
        y: i64,
        glyphs: Vec<PaintGlyph>,
        text: String,
    },
    Rect {
        x: i64,
        y: i64,
        w: i64,
        h: i64,
        color: u32,
    },
    Path {
        cmds: Vec<PathCmd>,
        line_w: i64,
        color: u32,
    },
}

/// Laid-out equation geometry and drawing items.
#[derive(Debug, Clone, PartialEq)]
pub struct EqBox {
    pub width: i64,
    /// Height above baseline (positive, layout units).
    pub ascent: i64,
    /// Depth below baseline (positive, layout units).
    pub descent: i64,
    pub items: Vec<EqDraw>,
}

impl EqBox {
    fn translate(&mut self, dx: i64, dy: i64) {
        for item in &mut self.items {
            match item {
                EqDraw::Glyphs { x, y, .. } => {
                    *x += dx;
                    *y += dy;
                }
                EqDraw::Rect { x, y, .. } => {
                    *x += dx;
                    *y += dy;
                }
                EqDraw::Path { cmds, .. } => {
                    for c in cmds.iter_mut() {
                        match c {
                            PathCmd::Move(x, y) | PathCmd::Line(x, y) => {
                                *x += dx;
                                *y += dy;
                            }
                            PathCmd::Cubic(a, b, c, d, e, f) => {
                                *a += dx;
                                *b += dy;
                                *c += dx;
                                *d += dy;
                                *e += dx;
                                *f += dy;
                            }
                            PathCmd::Close => {}
                        }
                    }
                }
            }
        }
    }
}

/// Emits an [`EqBox`] at `(x, baseline)` into `out`.
pub fn paint_equation(out: &mut Vec<Item>, eq_box: &EqBox, x: i64, baseline: i64) {
    for item in &eq_box.items {
        match item {
            EqDraw::Rect { x: rx, y: ry, w, h, color } => {
                out.push(Item::Rect { x: x + rx, y: baseline + ry, w: *w, h: *h, color: *color });
            }
            EqDraw::Glyphs { face, size, color, x: gx, y: gy, glyphs, text } => {
                out.push(Item::Glyphs(GlyphRun {
                    face: *face,
                    size: *size,
                    color: *color,
                    x: x + gx,
                    y: baseline + gy,
                    glyphs: glyphs.clone(),
                    text: text.clone(),
                    turn: None,
                }));
            }
            EqDraw::Path { cmds, line_w, color } => {
                let shifted = cmds
                    .iter()
                    .map(|c| match *c {
                        PathCmd::Move(px, py) => PathCmd::Move(x + px, baseline + py),
                        PathCmd::Line(px, py) => PathCmd::Line(x + px, baseline + py),
                        PathCmd::Cubic(a, b, c, d, e, f) => PathCmd::Cubic(x + a, baseline + b, x + c, baseline + d, x + e, baseline + f),
                        PathCmd::Close => PathCmd::Close,
                    })
                    .collect();
                out.push(Item::Path { cmds: shifted, fill: None, line: Some((*color, *line_w, crate::model::Dash::Solid)) });
            }
        }
    }
}

/// Lays out an equation in the given character format.
pub fn layout_equation(fonts: &dyn Fonts, fmt: &CharFormat, eq: &Equation) -> EqBox {
    layout_node(fonts, fmt, &eq.root, eq.display, 0)
}

fn scaled_fmt(fmt: &CharFormat, num: u32, den: u32) -> CharFormat {
    let mut f = fmt.clone();
    f.size = ((f.size as u32 * num / den).max(6)) as u16;
    f.vert = crate::model::VertAlign::Baseline;
    f.object = None;
    f.diagram = None;
    f.note = None;
    f.field = None;
    f.sequence = None;
    f.index_entry = None;
    f.equation = None;
    f
}

fn script_fmt(fmt: &CharFormat, level: usize) -> CharFormat {
    if level == 0 {
        scaled_fmt(fmt, 70, 100)
    } else {
        scaled_fmt(fmt, 55, 100)
    }
}

fn shape_text_box(fonts: &dyn Fonts, fmt: &CharFormat, text: &str, italic: bool) -> EqBox {
    let mut f = fmt.clone();
    f.italic = italic;
    f.vert = crate::model::VertAlign::Baseline;
    f.object = None;
    f.diagram = None;
    f.note = None;
    f.field = None;
    f.sequence = None;
    f.index_entry = None;
    f.equation = None;
    let (asc, desc, _) = fonts.metrics(&f);
    if text.is_empty() {
        return EqBox { width: 0, ascent: asc, descent: desc, items: Vec::new() };
    }
    let glyphs: Vec<Glyph> = fonts.shape(text, &f);
    let size = size_lu(&f);
    let mut items = Vec::new();
    let mut pen = 0i64;
    let mut i = 0usize;
    while i < glyphs.len() {
        let face = glyphs[i].face;
        let x0 = pen;
        let mut pglyphs = Vec::new();
        let mut rtext = String::new();
        let mut last_cluster = None;
        while i < glyphs.len() && glyphs[i].face == face {
            let g = glyphs[i];
            let range = if last_cluster == Some(g.cluster) {
                let n = rtext.len() as u32;
                n..n
            } else {
                let next = glyphs[i + 1..].iter().map(|n| n.cluster).find(|&c| c > g.cluster);
                let s = g.cluster as usize;
                let e = next.map_or(text.len(), |n| (n as usize).min(text.len()));
                let slice = text.get(s..e.max(s)).unwrap_or("");
                let n = rtext.len() as u32;
                rtext.push_str(slice);
                n..rtext.len() as u32
            };
            pglyphs.push(PaintGlyph { id: g.id, x: pen - x0 + g.dx, dy: g.dy, text: range });
            last_cluster = Some(g.cluster);
            pen += g.adv;
            i += 1;
        }
        items.push(EqDraw::Glyphs {
            face,
            size,
            color: f.color,
            x: x0,
            y: 0,
            glyphs: pglyphs,
            text: rtext,
        });
    }
    EqBox { width: pen, ascent: asc, descent: desc, items }
}

fn layout_node(fonts: &dyn Fonts, fmt: &CharFormat, node: &MathNode, display: bool, depth: usize) -> EqBox {
    if depth > MAX_EQUATION_DEPTH {
        return shape_text_box(fonts, fmt, "…", false);
    }
    let sz = size_lu(fmt);
    let (base_asc, base_desc, _) = fonts.metrics(fmt);
    let axis = (base_asc * 38 / 100).max(sz * 26 / 100);
    let rule = (sz / 16).max(LU / 2);

    match node {
        MathNode::Empty => EqBox { width: (sz / 4).max(LU), ascent: base_asc, descent: base_desc, items: Vec::new() },
        MathNode::Run { kind, text } => {
            let italic = match kind {
                MathRunKind::Ident => !text.chars().all(|c| ('Α'..='Ω').contains(&c)),
                MathRunKind::Number | MathRunKind::Op | MathRunKind::Text => false,
            };
            if *kind == MathRunKind::Op {
                let pad = if matches!(text.as_ref(), "," | ";" | "′" | "″") { 0 } else { sz / 8 };
                let mut b = shape_text_box(fonts, fmt, text, false);
                if pad > 0 {
                    b.translate(pad, 0);
                    b.width += pad * 2;
                }
                b
            } else {
                shape_text_box(fonts, fmt, text, italic)
            }
        }
        MathNode::Row(items) => {
            let mut boxes = Vec::with_capacity(items.len());
            let mut x = 0i64;
            let mut asc = base_asc;
            let mut desc = base_desc;
            for item in items {
                let mut b = layout_node(fonts, fmt, item, display, depth + 1);
                b.translate(x, 0);
                x += b.width;
                asc = asc.max(b.ascent);
                desc = desc.max(b.descent);
                boxes.push(b);
            }
            let mut draw = Vec::new();
            for b in boxes {
                draw.extend(b.items);
            }
            EqBox { width: x, ascent: asc, descent: desc, items: draw }
        }
        MathNode::Frac { num, den, bar } => {
            let sub_fmt = if display && depth == 0 { fmt.clone() } else { scaled_fmt(fmt, 82, 100) };
            let mut nb = layout_node(fonts, &sub_fmt, num, false, depth + 1);
            let mut db = layout_node(fonts, &sub_fmt, den, false, depth + 1);
            let pad = (sz / 10).max(LU);
            let w = nb.width.max(db.width) + pad * 2;
            let gap = (sz / 8).max(LU);
            let num_base = -axis - rule / 2 - gap - nb.descent;
            let den_base = -axis + rule / 2 + gap + db.ascent;
            nb.translate((w - nb.width) / 2, num_base);
            db.translate((w - db.width) / 2, den_base);
            let asc = (-(num_base - nb.ascent)).max(axis + rule);
            let desc = (den_base + db.descent).max(0);
            let mut items = Vec::new();
            items.extend(nb.items);
            items.extend(db.items);
            if *bar {
                items.push(EqDraw::Rect { x: 0, y: -axis - rule / 2, w, h: rule, color: fmt.color });
            }
            EqBox { width: w, ascent: asc, descent: desc, items }
        }
        MathNode::Sup { base, sup } => {
            let mut bb = layout_node(fonts, fmt, base, display, depth + 1);
            let sf = script_fmt(fmt, depth);
            let mut sb = layout_node(fonts, &sf, sup, false, depth + 1);
            let sup_y = -((bb.ascent * 55 / 100).max(sz * 36 / 100));
            let kern = sz / 16;
            sb.translate(bb.width + kern, sup_y);
            let asc = bb.ascent.max(-(sup_y - sb.ascent));
            let desc = bb.descent.max(sup_y + sb.descent);
            let width = bb.width + kern + sb.width;
            bb.items.extend(sb.items);
            EqBox { width, ascent: asc, descent: desc, items: bb.items }
        }
        MathNode::Sub { base, sub } => {
            let mut bb = layout_node(fonts, fmt, base, display, depth + 1);
            let sf = script_fmt(fmt, depth);
            let mut sb = layout_node(fonts, &sf, sub, false, depth + 1);
            let sub_y = (bb.descent / 2 + sz * 22 / 100).max(sz * 22 / 100);
            let kern = sz / 16;
            sb.translate(bb.width + kern, sub_y);
            let asc = bb.ascent.max(-(sub_y - sb.ascent));
            let desc = bb.descent.max(sub_y + sb.descent);
            let width = bb.width + kern + sb.width;
            bb.items.extend(sb.items);
            EqBox { width, ascent: asc, descent: desc, items: bb.items }
        }
        MathNode::SubSup { base, sub, sup } => {
            let mut bb = layout_node(fonts, fmt, base, display, depth + 1);
            let sf = script_fmt(fmt, depth);
            let mut sub_b = layout_node(fonts, &sf, sub, false, depth + 1);
            let mut sup_b = layout_node(fonts, &sf, sup, false, depth + 1);
            let sup_y = -((bb.ascent * 55 / 100).max(sz * 36 / 100));
            let mut sub_y = (bb.descent / 2 + sz * 22 / 100).max(sz * 22 / 100);
            let min_gap = (sz / 10).max(LU);
            if sup_y + sup_b.descent + min_gap > sub_y - sub_b.ascent {
                sub_y = sup_y + sup_b.descent + min_gap + sub_b.ascent;
            }
            let kern = sz / 16;
            sub_b.translate(bb.width + kern, sub_y);
            sup_b.translate(bb.width + kern, sup_y);
            let asc = bb.ascent.max(-(sup_y - sup_b.ascent));
            let desc = bb.descent.max(sub_y + sub_b.descent);
            let width = bb.width + kern + sub_b.width.max(sup_b.width);
            bb.items.extend(sub_b.items);
            bb.items.extend(sup_b.items);
            EqBox { width, ascent: asc, descent: desc, items: bb.items }
        }
        MathNode::Root { deg, base } => {
            let mut bb = layout_node(fonts, fmt, base, display, depth + 1);
            let gap = (sz / 8).max(LU);
            let bar_y = -(bb.ascent + gap + rule);
            let hook_w = (sz * 55 / 100).max(LU * 4);
            let mut deg_box = deg.as_ref().map(|d| {
                let df = scaled_fmt(fmt, 58, 100);
                layout_node(fonts, &df, d, false, depth + 1)
            });
            let deg_extra = deg_box.as_ref().map_or(0, |d| (d.width - hook_w * 45 / 100).max(0));
            let tick_x0 = deg_extra;
            let tick_x1 = deg_extra + hook_w * 42 / 100;
            let corner_x = deg_extra + hook_w;
            let bot_y = bb.descent.max(sz * 12 / 100);
            let shelf_y = -axis * 65 / 100;
            let pad_r = (sz / 10).max(LU);
            let end_x = corner_x + bb.width + pad_r;

            let mut items = Vec::new();
            let mut asc = (-bar_y) + rule;
            if let Some(mut db) = deg_box.take() {
                let dx = (tick_x1 - db.width).max(0);
                let dy = shelf_y - gap - db.descent;
                db.translate(dx, dy);
                asc = asc.max(-(dy - db.ascent));
                items.extend(db.items);
            }
            bb.translate(corner_x + sz / 12, 0);
            items.extend(bb.items);
            let cmds = vec![
                PathCmd::Move(tick_x0, shelf_y),
                PathCmd::Line(tick_x0 + (tick_x1 - tick_x0) / 3, shelf_y),
                PathCmd::Line(tick_x1, bot_y),
                PathCmd::Line(corner_x, bar_y),
                PathCmd::Line(end_x + sz / 12, bar_y),
            ];
            items.push(EqDraw::Path { cmds, line_w: rule, color: fmt.color });
            EqBox { width: end_x + sz / 12, ascent: asc, descent: bot_y.max(bb.descent), items }
        }
        MathNode::Delim { open, close, sep, items } => {
            let mut inner_boxes = Vec::new();
            let mut ix = 0i64;
            let mut asc = base_asc;
            let mut desc = base_desc;
            for (k, item) in items.iter().enumerate() {
                if k > 0 {
                    let s = sep.map(|c| format!("{c} ")).unwrap_or_else(|| ", ".to_string());
                    let mut sb = shape_text_box(fonts, fmt, &s, false);
                    sb.translate(ix, 0);
                    ix += sb.width;
                    asc = asc.max(sb.ascent);
                    desc = desc.max(sb.descent);
                    inner_boxes.push(sb);
                }
                let mut b = layout_node(fonts, fmt, item, display, depth + 1);
                b.translate(ix, 0);
                ix += b.width;
                asc = asc.max(b.ascent);
                desc = desc.max(b.descent);
                inner_boxes.push(b);
            }
            let tall = asc + desc > (base_asc + base_desc) * 135 / 100;
            let mut out_items = Vec::new();
            let mut x = 0i64;
            if *open != '\0' {
                let mut ob = if tall {
                    draw_tall_delim(*open, asc, desc, sz, rule, fmt.color)
                } else {
                    shape_text_box(fonts, fmt, &open.to_string(), false)
                };
                ob.translate(x, 0);
                x += ob.width;
                asc = asc.max(ob.ascent);
                desc = desc.max(ob.descent);
                out_items.extend(ob.items);
            }
            for mut b in inner_boxes {
                b.translate(x, 0);
                out_items.extend(b.items);
            }
            x += ix;
            if *close != '\0' {
                let mut cb = if tall {
                    draw_tall_delim(*close, asc, desc, sz, rule, fmt.color)
                } else {
                    shape_text_box(fonts, fmt, &close.to_string(), false)
                };
                cb.translate(x, 0);
                x += cb.width;
                asc = asc.max(cb.ascent);
                desc = desc.max(cb.descent);
                out_items.extend(cb.items);
            }
            EqBox { width: x, ascent: asc, descent: desc, items: out_items }
        }
        MathNode::Nary { op, sub, sup, body } => {
            let op_fmt = scaled_fmt(fmt, if display { 145 } else { 115 }, 100);
            let mut ob = shape_text_box(fonts, &op_fmt, &op.to_string(), false);
            // Center operator vertically around math axis.
            let op_shift = ((ob.ascent - ob.descent) / 2) - axis;
            ob.translate(0, op_shift);
            let op_asc = ob.ascent - op_shift;
            let op_desc = ob.descent + op_shift;

            let sf = script_fmt(fmt, depth);
            let sub_b = sub.as_ref().map(|s| layout_node(fonts, &sf, s, false, depth + 1));
            let sup_b = sup.as_ref().map(|s| layout_node(fonts, &sf, s, false, depth + 1));

            let mut items = Vec::new();
            let mut head_w = ob.width;
            let mut asc = op_asc;
            let mut desc = op_desc;

            if display {
                let max_w = head_w
                    .max(sub_b.as_ref().map_or(0, |b| b.width))
                    .max(sup_b.as_ref().map_or(0, |b| b.width));
                ob.translate((max_w - ob.width) / 2, 0);
                items.extend(ob.items);
                let gap = (sz / 10).max(LU);
                if let Some(mut ub) = sup_b {
                    let y = -(op_asc + gap + ub.descent);
                    ub.translate((max_w - ub.width) / 2, y);
                    asc = asc.max(-(y - ub.ascent));
                    items.extend(ub.items);
                }
                if let Some(mut lb) = sub_b {
                    let y = op_desc + gap + lb.ascent;
                    lb.translate((max_w - lb.width) / 2, y);
                    desc = desc.max(y + lb.descent);
                    items.extend(lb.items);
                }
                head_w = max_w;
            } else {
                items.extend(ob.items);
                let kern = sz / 12;
                let mut lim_w = 0i64;
                if let Some(mut ub) = sup_b {
                    let y = -((op_asc * 55 / 100).max(sz * 38 / 100));
                    ub.translate(head_w + kern, y);
                    asc = asc.max(-(y - ub.ascent));
                    lim_w = lim_w.max(ub.width);
                    items.extend(ub.items);
                }
                if let Some(mut lb) = sub_b {
                    let y = (op_desc * 65 / 100).max(sz * 25 / 100);
                    lb.translate(head_w + kern, y);
                    desc = desc.max(y + lb.descent);
                    lim_w = lim_w.max(lb.width);
                    items.extend(lb.items);
                }
                if lim_w > 0 {
                    head_w += kern + lim_w;
                }
            }

            if !matches!(body.as_ref(), MathNode::Empty) {
                let gap = (sz / 6).max(LU);
                let mut bb = layout_node(fonts, fmt, body, display, depth + 1);
                bb.translate(head_w + gap, 0);
                asc = asc.max(bb.ascent);
                desc = desc.max(bb.descent);
                head_w += gap + bb.width;
                items.extend(bb.items);
            }
            EqBox { width: head_w, ascent: asc, descent: desc, items }
        }
        MathNode::Limits { base, under, over } => {
            let mut bb = layout_node(fonts, fmt, base, display, depth + 1);
            let sf = script_fmt(fmt, depth);
            let ub = under.as_ref().map(|u| layout_node(fonts, &sf, u, false, depth + 1));
            let ob = over.as_ref().map(|o| layout_node(fonts, &sf, o, false, depth + 1));
            let max_w = bb
                .width
                .max(ub.as_ref().map_or(0, |b| b.width))
                .max(ob.as_ref().map_or(0, |b| b.width));
            let gap = (sz / 10).max(LU);
            bb.translate((max_w - bb.width) / 2, 0);
            let mut asc = bb.ascent;
            let mut desc = bb.descent;
            let mut items = bb.items;
            if let Some(mut o) = ob {
                let y = -(asc + gap + o.descent);
                o.translate((max_w - o.width) / 2, y);
                asc = -(y - o.ascent);
                items.extend(o.items);
            }
            if let Some(mut u) = ub {
                let y = desc + gap + u.ascent;
                u.translate((max_w - u.width) / 2, y);
                desc = y + u.descent;
                items.extend(u.items);
            }
            EqBox { width: max_w, ascent: asc, descent: desc, items }
        }
        MathNode::Accent { kind, base } => {
            let mut bb = layout_node(fonts, fmt, base, display, depth + 1);
            let gap = (sz / 10).max(LU);
            let mut asc = bb.ascent;
            let mut desc = bb.descent;
            let w = bb.width.max(sz * 4 / 10);
            let x0 = (w - bb.width) / 2;
            bb.translate(x0, 0);
            let mut items = bb.items;
            let top_y = -(asc + gap);
            match kind {
                AccentKind::Bar => {
                    items.push(EqDraw::Rect { x: 0, y: top_y - rule, w, h: rule, color: fmt.color });
                    asc += gap + rule;
                }
                AccentKind::UnderBar => {
                    items.push(EqDraw::Rect { x: 0, y: desc + gap, w, h: rule, color: fmt.color });
                    desc += gap + rule;
                }
                AccentKind::Hat => {
                    let h = (sz * 16 / 100).max(LU * 2);
                    let cmds = vec![
                        PathCmd::Move(w / 6, top_y),
                        PathCmd::Line(w / 2, top_y - h),
                        PathCmd::Line(w * 5 / 6, top_y),
                    ];
                    items.push(EqDraw::Path { cmds, line_w: rule, color: fmt.color });
                    asc += gap + h + rule;
                }
                AccentKind::Tilde => {
                    let h = (sz * 12 / 100).max(LU * 2);
                    let cmds = vec![
                        PathCmd::Move(w / 8, top_y - h / 2),
                        PathCmd::Cubic(w * 3 / 8, top_y - h * 3 / 2, w * 5 / 8, top_y + h / 2, w * 7 / 8, top_y - h / 2),
                    ];
                    items.push(EqDraw::Path { cmds, line_w: rule, color: fmt.color });
                    asc += gap + h + rule;
                }
                AccentKind::Vec => {
                    let h = (sz * 14 / 100).max(LU * 2);
                    let y = top_y - h / 2;
                    let cmds = vec![
                        PathCmd::Move(w / 10, y),
                        PathCmd::Line(w * 9 / 10, y),
                        PathCmd::Move(w * 9 / 10 - h, y - h / 2),
                        PathCmd::Line(w * 9 / 10, y),
                        PathCmd::Line(w * 9 / 10 - h, y + h / 2),
                    ];
                    items.push(EqDraw::Path { cmds, line_w: rule, color: fmt.color });
                    asc += gap + h + rule;
                }
                AccentKind::Dot => {
                    let d = (rule * 2).max(LU * 2);
                    items.push(EqDraw::Rect { x: (w - d) / 2, y: top_y - d, w: d, h: d, color: fmt.color });
                    asc += gap + d;
                }
                AccentKind::DDot => {
                    let d = (rule * 2).max(LU * 2);
                    items.push(EqDraw::Rect { x: w / 2 - d - d / 2, y: top_y - d, w: d, h: d, color: fmt.color });
                    items.push(EqDraw::Rect { x: w / 2 + d / 2, y: top_y - d, w: d, h: d, color: fmt.color });
                    asc += gap + d;
                }
            }
            EqBox { width: w, ascent: asc, descent: desc, items }
        }
        MathNode::Matrix { rows } => {
            if rows.is_empty() {
                return EqBox { width: 0, ascent: base_asc, descent: base_desc, items: Vec::new() };
            }
            let ncols = rows.iter().map(Vec::len).max().unwrap_or(0);
            if ncols == 0 {
                return EqBox { width: 0, ascent: base_asc, descent: base_desc, items: Vec::new() };
            }
            let cell_fmt = if display { fmt.clone() } else { scaled_fmt(fmt, 85, 100) };
            let mut grid: Vec<Vec<EqBox>> = Vec::with_capacity(rows.len());
            let mut col_w = vec![0i64; ncols];
            let mut row_asc = vec![0i64; rows.len()];
            let mut row_desc = vec![0i64; rows.len()];
            for (r, row) in rows.iter().enumerate() {
                let mut rboxes = Vec::with_capacity(row.len());
                for (c, cell) in row.iter().enumerate() {
                    let b = layout_node(fonts, &cell_fmt, cell, false, depth + 1);
                    col_w[c] = col_w[c].max(b.width);
                    row_asc[r] = row_asc[r].max(b.ascent);
                    row_desc[r] = row_desc[r].max(b.descent);
                    rboxes.push(b);
                }
                grid.push(rboxes);
            }
            let col_gap = (sz * 55 / 100).max(LU * 4);
            let row_gap = (sz * 25 / 100).max(LU * 2);
            let total_w: i64 = col_w.iter().sum::<i64>() + col_gap * (ncols.saturating_sub(1) as i64);
            let total_h: i64 = row_asc.iter().sum::<i64>() + row_desc.iter().sum::<i64>() + row_gap * (rows.len().saturating_sub(1) as i64);
            // Center the matrix vertically on the math axis (-axis).
            let top_y = -axis - total_h / 2;
            let mut items = Vec::new();
            let mut y = top_y;
            for (r, rboxes) in grid.into_iter().enumerate() {
                let baseline_y = y + row_asc[r];
                let mut x = 0i64;
                for (c, mut b) in rboxes.into_iter().enumerate() {
                    b.translate(x + (col_w[c] - b.width) / 2, baseline_y);
                    items.extend(b.items);
                    x += col_w[c] + col_gap;
                }
                y += row_asc[r] + row_desc[r] + row_gap;
            }
            EqBox {
                width: total_w,
                ascent: (-top_y).max(base_asc),
                descent: (top_y + total_h).max(base_desc),
                items,
            }
        }
    }
}

fn draw_tall_delim(ch: char, asc: i64, desc: i64, sz: i64, rule: i64, color: u32) -> EqBox {
    let top = -asc;
    let bot = desc;
    let mid = (top + bot) / 2;
    let w = match ch {
        '|' => (sz * 28 / 100).max(LU * 3),
        '‖' => (sz * 42 / 100).max(LU * 4),
        _ => (sz * 38 / 100).max(LU * 4),
    };
    let cmds = match ch {
        '(' => vec![
            PathCmd::Move(w * 4 / 5, top),
            PathCmd::Cubic(w / 5, top + (bot - top) / 4, w / 5, bot - (bot - top) / 4, w * 4 / 5, bot),
        ],
        ')' => vec![
            PathCmd::Move(w / 5, top),
            PathCmd::Cubic(w * 4 / 5, top + (bot - top) / 4, w * 4 / 5, bot - (bot - top) / 4, w / 5, bot),
        ],
        '[' => vec![
            PathCmd::Move(w * 4 / 5, top),
            PathCmd::Line(w / 4, top),
            PathCmd::Line(w / 4, bot),
            PathCmd::Line(w * 4 / 5, bot),
        ],
        ']' => vec![
            PathCmd::Move(w / 5, top),
            PathCmd::Line(w * 3 / 4, top),
            PathCmd::Line(w * 3 / 4, bot),
            PathCmd::Line(w / 5, bot),
        ],
        '{' => vec![
            PathCmd::Move(w * 4 / 5, top),
            PathCmd::Cubic(w * 2 / 5, top, w * 3 / 5, mid - (bot - top) / 10, w / 6, mid),
            PathCmd::Cubic(w * 3 / 5, mid + (bot - top) / 10, w * 2 / 5, bot, w * 4 / 5, bot),
        ],
        '}' => vec![
            PathCmd::Move(w / 5, top),
            PathCmd::Cubic(w * 3 / 5, top, w * 2 / 5, mid - (bot - top) / 10, w * 5 / 6, mid),
            PathCmd::Cubic(w * 2 / 5, mid + (bot - top) / 10, w * 3 / 5, bot, w / 5, bot),
        ],
        '|' => vec![PathCmd::Move(w / 2, top), PathCmd::Line(w / 2, bot)],
        '‖' => vec![
            PathCmd::Move(w / 3, top),
            PathCmd::Line(w / 3, bot),
            PathCmd::Move(w * 2 / 3, top),
            PathCmd::Line(w * 2 / 3, bot),
        ],
        _ => vec![PathCmd::Move(w / 2, top), PathCmd::Line(w / 2, bot)],
    };
    EqBox {
        width: w,
        ascent: asc,
        descent: desc,
        items: vec![EqDraw::Path { cmds, line_w: rule, color }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::FixedFonts;

    #[test]
    fn quadratic_formula_roundtrips_linear() {
        let eq = Equation::parse_linear("x = (-b ± √(b^2-4ac))/(2a)").unwrap();
        let linear = eq.to_linear();
        let reparsed = Equation::parse_linear(&linear).unwrap();
        assert_eq!(eq, reparsed);
        let b = layout_equation(&FixedFonts, &CharFormat::default(), &eq);
        assert!(b.width > 0 && b.ascent > 0 && b.descent > 0);
        assert!(b.items.iter().any(|i| matches!(i, EqDraw::Rect { .. })), "fraction bar drawn");
        assert!(b.items.iter().any(|i| matches!(i, EqDraw::Path { .. })), "radical hook drawn");
    }

    #[test]
    fn constructs_and_symbols_parse_and_layout() {
        let cases = [
            "∑_{i=1}^n i^2 = n(n+1)(2n+1)/6",
            "∫_0^∞ e^(-x^2) dx = √π/2",
            "∏_{k=1}^n a_k",
            "root(3, x + y)",
            "lim_{x → 0} sin(x)/x = 1",
            "matrix(1, 0; 0, 1)",
            "[a, b; c, d]",
            "hat(x) + bar(y) + vec(v) + tilde(z)",
            "alpha + beta != gamma <= delta >= theta",
        ];
        for src in cases {
            let eq = Equation::parse_linear_with(src, true).unwrap();
            let rt = Equation::parse_linear_with(&eq.to_linear(), true).unwrap();
            assert_eq!(eq, rt, "round-trip mismatch for {src}");
            let b = layout_equation(&FixedFonts, &CharFormat::default(), &eq);
            assert!(b.width > 0);
        }
    }

    #[test]
    fn hostile_deep_and_oversized_equations_are_rejected() {
        let deep = "(".repeat(70) + "x" + &")".repeat(70);
        assert_eq!(Equation::parse_linear(&deep), Err(EqParseError::TooDeep));

        let deep_frac = "1/".repeat(70) + "2";
        assert_eq!(Equation::parse_linear(&deep_frac), Err(EqParseError::TooDeep));

        let too_long = "x+".repeat(MAX_EQUATION_LEN);
        assert_eq!(Equation::parse_linear(&too_long), Err(EqParseError::TooLong));

        let big_mat = format!("matrix({})", vec!["1"; 40].join(", "));
        assert_eq!(Equation::parse_linear(&big_mat), Err(EqParseError::MatrixTooLarge));

        assert_eq!(Equation::parse_linear("x + \x01"), Err(EqParseError::ControlChar));
        assert_eq!(Equation::parse_linear(""), Err(EqParseError::Empty));
        assert!(matches!(Equation::parse_linear("(x + 1"), Err(EqParseError::UnclosedDelimiter('('))));
    }
}
