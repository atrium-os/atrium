//! Hardened clean-room Graphviz DOT (`.dot`) lexer & parser -> native
//! `officina_diagram::model::Diagram`.
//!
//! Enforces strict hostile-input ceilings (`MAX_INPUT_BYTES = 8 MiB`,
//! `MAX_TOKENS = 200_000`, `MAX_NODES = 4_096`, `MAX_EDGES = 16_384`,
//! `MAX_SUBGRAPH_DEPTH = 32`, valid UTF-8, no control bombs, bounded HTML
//! nesting), builds native shapes, `cluster_*` containers, and glued 1D
//! connectors, and runs `officina_diagram::layout::auto_layout_ops`.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use officina_diagram::layout::{LayoutAlgorithm, LayoutDir};
use officina_diagram::model::*;

use crate::mermaid::read::{
    apply_layout_and_fit, build_node_shape, make_container_shape, make_glued_connector,
    normalize_label_breaks, parse_color_value, truncate_label, truncate_name, validate_text_input,
    NodeShapeKind,
};
use crate::report::{Kind, Report};

/// Maximum accepted raw input size (8 MiB).
pub const MAX_INPUT_BYTES: usize = 8 << 20;
/// Maximum lexical tokens accepted from one DOT file.
pub const MAX_TOKENS: usize = 200_000;
/// Maximum nodes created.
pub const MAX_NODES: usize = 4_096;
/// Maximum edges created.
pub const MAX_EDGES: usize = 16_384;
/// Maximum nested subgraph depth.
pub const MAX_SUBGRAPH_DEPTH: usize = 32;

const MAX_LABEL_BYTES: usize = 4_096;
const MAX_HTML_DEPTH: usize = 64;
const MAX_ATTRS_PER_LIST: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DotError {
    InvalidUtf8,
    ControlChar,
    Limit(String),
    Syntax(String),
}

impl fmt::Display for DotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DotError::InvalidUtf8 => write!(f, "DOT input is not valid UTF-8"),
            DotError::ControlChar => write!(f, "DOT input contains disallowed control characters"),
            DotError::Limit(m) => write!(f, "DOT limit exceeded: {m}"),
            DotError::Syntax(m) => write!(f, "DOT syntax error: {m}"),
        }
    }
}

impl std::error::Error for DotError {}

/// Import statistics and structured fidelity report returned alongside a read diagram.
#[derive(Debug, Default)]
pub struct Loaded {
    pub report: Report,
    pub pages: u64,
    pub shapes: u64,
    pub nodes: u64,
    pub edges: u64,
}

// ── Bounded Lexer ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    Ident(String),
    Str(String),
    Html(String),
    Arrow,    // ->
    Undir,    // --
    LBrace,   // {
    RBrace,   // }
    LBracket, // [
    RBracket, // ]
    Eq,       // =
    Comma,    // ,
    Semi,     // ;
    Colon,    // :
    Plus,     // +
}

fn lex_dot(src: &str, report: &mut Report) -> Result<Vec<Tok>, DotError> {
    let s = src.strip_prefix('\u{feff}').unwrap_or(src);
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut tokens: Vec<Tok> = Vec::new();

    let push_tok = |tokens: &mut Vec<Tok>, tok: Tok| -> Result<(), DotError> {
        if tokens.len() >= MAX_TOKENS {
            return Err(DotError::Limit(format!(
                "token count exceeds MAX_TOKENS ({MAX_TOKENS})"
            )));
        }
        tokens.push(tok);
        Ok(())
    };

    while i < bytes.len() {
        let b = bytes[i];
        // Whitespace
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comments: `// ...` or `# ...`
        if b == b'#' || (b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment: `/* ... */`
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            let mut closed = false;
            while i + 1 < bytes.len() {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(DotError::Syntax("unclosed block comment /*".into()));
            }
            continue;
        }
        // Double-quoted string
        if b == b'"' {
            i += 1;
            let mut buf = String::new();
            let mut closed = false;
            let mut truncated = false;
            while i < bytes.len() {
                let c = bytes[i];
                if c == b'\\' && i + 1 < bytes.len() {
                    if let Some(ch) = s[i + 1..].chars().next() {
                        i += 1 + ch.len_utf8();
                        match ch {
                            'n' | 'l' | 'r' => {
                                if buf.len() < MAX_LABEL_BYTES {
                                    buf.push('\n');
                                } else {
                                    truncated = true;
                                }
                            }
                            't' => {
                                if buf.len() < MAX_LABEL_BYTES {
                                    buf.push('\t');
                                } else {
                                    truncated = true;
                                }
                            }
                            '"' => {
                                if buf.len() < MAX_LABEL_BYTES {
                                    buf.push('"');
                                } else {
                                    truncated = true;
                                }
                            }
                            '\\' => {
                                if buf.len() < MAX_LABEL_BYTES {
                                    buf.push('\\');
                                } else {
                                    truncated = true;
                                }
                            }
                            '\n' => {} // line continuation
                            other => {
                                if buf.len() + 1 + other.len_utf8() <= MAX_LABEL_BYTES {
                                    buf.push('\\');
                                    buf.push(other);
                                } else {
                                    truncated = true;
                                }
                            }
                        }
                        continue;
                    }
                }
                if c == b'"' {
                    i += 1;
                    closed = true;
                    break;
                }
                if let Some(ch) = s[i..].chars().next() {
                    if buf.len() + ch.len_utf8() <= MAX_LABEL_BYTES {
                        buf.push(ch);
                    } else {
                        truncated = true;
                    }
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
            if !closed {
                return Err(DotError::Syntax("unclosed string literal".into()));
            }
            if truncated {
                report.note(Kind::Dropped, "oversized DOT string truncated to 4 KiB");
            }
            push_tok(&mut tokens, Tok::Str(buf))?;
            continue;
        }
        // HTML-like label `<...>`
        if b == b'<' {
            let start = i;
            let mut depth = 0usize;
            let mut closed = false;
            while i < bytes.len() {
                match bytes[i] {
                    b'<' => {
                        depth += 1;
                        if depth > MAX_HTML_DEPTH {
                            return Err(DotError::Limit(format!(
                                "HTML-like label nesting exceeds limit ({MAX_HTML_DEPTH})"
                            )));
                        }
                        i += 1;
                    }
                    b'>' => {
                        depth = depth.saturating_sub(1);
                        i += 1;
                        if depth == 0 {
                            closed = true;
                            break;
                        }
                    }
                    _ => i += 1,
                }
            }
            if !closed {
                return Err(DotError::Syntax("unclosed HTML-like label '<'".into()));
            }
            let inner = &s[start + 1..i - 1];
            let plain = strip_html_label(inner, report)?;
            push_tok(&mut tokens, Tok::Html(plain))?;
            continue;
        }
        // Two-char edge operators
        if b == b'-' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'>' {
                i += 2;
                push_tok(&mut tokens, Tok::Arrow)?;
                continue;
            }
            if bytes[i + 1] == b'-' {
                i += 2;
                push_tok(&mut tokens, Tok::Undir)?;
                continue;
            }
        }
        // Single-char punctuation
        let single = match b {
            b'{' => Some(Tok::LBrace),
            b'}' => Some(Tok::RBrace),
            b'[' => Some(Tok::LBracket),
            b']' => Some(Tok::RBracket),
            b'=' => Some(Tok::Eq),
            b',' => Some(Tok::Comma),
            b';' => Some(Tok::Semi),
            b':' => Some(Tok::Colon),
            b'+' => Some(Tok::Plus),
            _ => None,
        };
        if let Some(tok) = single {
            i += 1;
            push_tok(&mut tokens, tok)?;
            continue;
        }
        // Numeric literal or identifier
        if b == b'-' || b == b'.' || b.is_ascii_digit() || b.is_ascii_alphabetic() || b == b'_' || b >= 0x80 {
            let start = i;
            if b == b'-' {
                i += 1;
            }
            while i < bytes.len() {
                let c = bytes[i];
                if c.is_ascii_alphanumeric() || c == b'_' || c == b'.' || c >= 0x80 {
                    i += 1;
                } else {
                    break;
                }
            }
            let end = i.max(start + 1);
            let mut safe_end = end;
            while safe_end < bytes.len() && !s.is_char_boundary(safe_end) {
                safe_end += 1;
            }
            let word = &s[start..safe_end];
            i = safe_end;
            push_tok(&mut tokens, Tok::Ident(truncate_name(word)))?;
            continue;
        }
        // Skip unexpected single character safely without looping
        if let Some(ch) = s[i..].chars().next() {
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    Ok(tokens)
}

/// Strips HTML tags from a DOT HTML-like label, preserving line breaks, enforcing
/// element nesting depth `<= MAX_HTML_DEPTH`, and unescaping entities.
fn strip_html_label(raw: &str, report: &mut Report) -> Result<String, DotError> {
    let mut out = String::new();
    let mut in_tag = false;
    let mut tag_buf = String::new();
    let mut elem_depth = 0usize;
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    let mut truncated = false;

    while i < bytes.len() {
        let ch = match raw[i..].chars().next() {
            Some(c) => c,
            None => break,
        };
        i += ch.len_utf8();
        if ch == '<' {
            in_tag = true;
            tag_buf.clear();
            continue;
        }
        if in_tag {
            if ch == '>' {
                in_tag = false;
                let trimmed_tag = tag_buf.trim();
                let self_closing = trimmed_tag.ends_with('/');
                let tag = trimmed_tag
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_end_matches('/')
                    .to_ascii_lowercase();
                if tag.starts_with('/') {
                    elem_depth = elem_depth.saturating_sub(1);
                } else if !self_closing && !tag.is_empty() && !matches!(tag.as_str(), "br" | "hr" | "img") {
                    elem_depth += 1;
                    if elem_depth > MAX_HTML_DEPTH {
                        return Err(DotError::Limit(format!(
                            "HTML-like label element nesting exceeds limit ({MAX_HTML_DEPTH})"
                        )));
                    }
                }
                if matches!(tag.as_str(), "br" | "/tr" | "/p" | "hr") && !out.ends_with('\n') && !out.is_empty() {
                    if out.len() < MAX_LABEL_BYTES {
                        out.push('\n');
                    }
                } else if tag == "/td" && !out.ends_with('\n') && !out.ends_with(' ') && !out.is_empty() {
                    if out.len() + 3 <= MAX_LABEL_BYTES {
                        out.push_str(" | ");
                    }
                }
            } else if tag_buf.len() < 64 {
                tag_buf.push(ch);
            }
            continue;
        }
        if out.len() + ch.len_utf8() <= MAX_LABEL_BYTES {
            out.push(ch);
        } else {
            truncated = true;
        }
    }

    if truncated {
        report.note(Kind::Dropped, "oversized DOT HTML label truncated to 4 KiB");
    }

    // Decode common HTML entities and clean up blank padding around newlines.
    let decoded = decode_html_entities(&out);
    let cleaned_lines: Vec<String> = decoded
        .lines()
        .map(|l| {
            let t = l.trim().trim_end_matches('|').trim();
            t.split_whitespace().collect::<Vec<_>>().join(" ")
        })
        .filter(|l| !l.is_empty())
        .collect();
    Ok(truncate_label(&cleaned_lines.join("\n"), MAX_LABEL_BYTES, report))
}

fn decode_html_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        let win = &after.as_bytes()[..after.len().min(11)];
        if let Some(semi) = win.iter().position(|&b| b == b';') {
            let ent = &after[1..semi];
            let repl = match ent {
                "amp" => Some("&"),
                "lt" => Some("<"),
                "gt" => Some(">"),
                "quot" => Some("\""),
                "apos" => Some("'"),
                "nbsp" => Some(" "),
                _ => None,
            };
            if let Some(r) = repl {
                out.push_str(r);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &after[1..];
    }
    out.push_str(rest);
    out
}

fn is_recognized_dot_attr(key: &str) -> bool {
    matches!(
        key,
        "shape" | "style" | "label" | "fillcolor" | "bgcolor" | "color" | "fontcolor" | "dir" | "rankdir"
    )
}

fn insert_bounded_dot_attr(map: &mut AttrMap, key: String, val: String) {
    if !is_recognized_dot_attr(&key) {
        return;
    }
    let bounded = if key == "label" {
        val
    } else if val.len() <= 256 {
        val
    } else {
        let mut end = 256;
        while end > 0 && !val.is_char_boundary(end) {
            end -= 1;
        }
        val[..end].to_string()
    };
    map.insert(key, bounded);
}

// ── Parser & Graph Model ─────────────────────────────────────────────────────

type AttrMap = BTreeMap<String, String>;

#[derive(Debug, Clone)]
struct DotNode {
    id: String,
    attrs: AttrMap,
    owner_cluster: Option<usize>,
}

#[derive(Debug, Clone)]
struct DotEdge {
    src: String,
    dst: String,
    attrs: AttrMap,
}

#[derive(Debug, Clone)]
struct DotCluster {
    id: String,
    attrs: AttrMap,
    depth: usize,
    members_nodes: Vec<String>,
    members_clusters: Vec<usize>,
}

#[derive(Debug, Clone, Default)]
struct ScopeDefaults {
    node: AttrMap,
    edge: AttrMap,
}

struct Parser<'a> {
    toks: &'a [Tok],
    pos: usize,
    directed: bool,
    graph_name: String,
    graph_attrs: AttrMap,
    node_order: Vec<String>,
    nodes: HashMap<String, DotNode>,
    edges: Vec<DotEdge>,
    clusters: Vec<DotCluster>,
    report: &'a mut Report,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a Tok> {
        self.toks.get(self.pos)
    }

    fn peek_n(&self, offset: usize) -> Option<&'a Tok> {
        self.toks.get(self.pos.saturating_add(offset))
    }

    fn next(&mut self) -> Option<&'a Tok> {
        let t = self.toks.get(self.pos)?;
        self.pos += 1;
        Some(t)
    }

    fn is_ident_ci(&self, word: &str) -> bool {
        matches!(self.peek(), Some(Tok::Ident(s)) if s.eq_ignore_ascii_case(word))
    }

    /// Reads an ID (Ident, Str with `+` concatenation, or Html).
    fn read_id(&mut self) -> Option<String> {
        let first = match self.peek()? {
            Tok::Ident(s) => {
                self.pos += 1;
                return Some(s.clone());
            }
            Tok::Html(s) => {
                self.pos += 1;
                return Some(s.clone());
            }
            Tok::Str(s) => {
                self.pos += 1;
                s.clone()
            }
            _ => return None,
        };
        // Handle DOT string concatenation: `"foo" + "bar"`
        let mut combined = first;
        let mut concat_steps = 0usize;
        while matches!(self.peek(), Some(Tok::Plus)) && concat_steps < 64 {
            if let Some(Tok::Str(rhs)) = self.peek_n(1) {
                self.pos += 2;
                concat_steps += 1;
                if combined.len() + rhs.len() <= MAX_LABEL_BYTES {
                    combined.push_str(rhs);
                } else {
                    self.report.note(Kind::Dropped, "concatenated DOT string truncated to 4 KiB");
                    let avail = MAX_LABEL_BYTES.saturating_sub(combined.len());
                    let mut end = avail.min(rhs.len());
                    while end > 0 && !rhs.is_char_boundary(end) {
                        end -= 1;
                    }
                    combined.push_str(&rhs[..end]);
                }
            } else {
                break;
            }
        }
        Some(combined)
    }

    fn read_attr_lists(&mut self) -> Result<AttrMap, DotError> {
        let mut out = AttrMap::new();
        let mut count = 0usize;
        while matches!(self.peek(), Some(Tok::LBracket)) {
            self.pos += 1;
            while let Some(tok) = self.peek() {
                if matches!(tok, Tok::RBracket) {
                    self.pos += 1;
                    break;
                }
                if matches!(tok, Tok::Comma | Tok::Semi) {
                    self.pos += 1;
                    continue;
                }
                let Some(k) = self.read_id() else {
                    self.pos += 1;
                    continue;
                };
                count += 1;
                if count > MAX_ATTRS_PER_LIST {
                    return Err(DotError::Limit(format!(
                        "attribute list exceeds {MAX_ATTRS_PER_LIST} entries"
                    )));
                }
                let lk = k.to_ascii_lowercase();
                if matches!(self.peek(), Some(Tok::Eq)) {
                    self.pos += 1;
                    let v = self.read_id().unwrap_or_default();
                    insert_bounded_dot_attr(&mut out, lk, v);
                } else {
                    insert_bounded_dot_attr(&mut out, lk, "true".into());
                }
            }
        }
        Ok(out)
    }

    fn skip_optional_port(&mut self) {
        for _ in 0..2 {
            if matches!(self.peek(), Some(Tok::Colon)) {
                self.pos += 1;
                let _ = self.read_id();
            } else {
                break;
            }
        }
    }

    fn ensure_node(
        &mut self,
        id: &str,
        defaults: &ScopeDefaults,
        cur_cluster: Option<usize>,
    ) -> Result<String, DotError> {
        let key = truncate_name(id);
        if let Some(existing) = self.nodes.get_mut(&key) {
            if existing.owner_cluster.is_none() {
                if let Some(ci) = cur_cluster {
                    existing.owner_cluster = Some(ci);
                    if let Some(cl) = self.clusters.get_mut(ci) {
                        cl.members_nodes.push(key.clone());
                    }
                }
            }
            return Ok(key);
        }
        if self.nodes.len() >= MAX_NODES {
            return Err(DotError::Limit(format!(
                "node count exceeds MAX_NODES ({MAX_NODES})"
            )));
        }
        if let Some(ci) = cur_cluster {
            if let Some(cl) = self.clusters.get_mut(ci) {
                cl.members_nodes.push(key.clone());
            }
        }
        self.node_order.push(key.clone());
        self.nodes.insert(
            key.clone(),
            DotNode {
                id: key.clone(),
                attrs: defaults.node.clone(),
                owner_cluster: cur_cluster,
            },
        );
        Ok(key)
    }

    fn parse_stmt_list(
        &mut self,
        mut defaults: ScopeDefaults,
        cur_cluster: Option<usize>,
        depth: usize,
        collect_nodes: Option<&mut Vec<String>>,
    ) -> Result<(), DotError> {
        let mut collected = collect_nodes;
        while let Some(tok) = self.peek() {
            if matches!(tok, Tok::RBrace) {
                break;
            }
            if matches!(tok, Tok::Semi | Tok::Comma) {
                self.pos += 1;
                continue;
            }

            // Default attribute statements: `graph [...]`, `node [...]`, `edge [...]`
            if self.is_ident_ci("graph") && matches!(self.peek_n(1), Some(Tok::LBracket)) {
                self.pos += 1;
                let attrs = self.read_attr_lists()?;
                if let Some(ci) = cur_cluster {
                    if let Some(cl) = self.clusters.get_mut(ci) {
                        for (k, v) in attrs {
                            cl.attrs.insert(k, v);
                        }
                    }
                } else {
                    for (k, v) in attrs {
                        self.graph_attrs.insert(k, v);
                    }
                }
                continue;
            }
            if self.is_ident_ci("node") && matches!(self.peek_n(1), Some(Tok::LBracket)) {
                self.pos += 1;
                let attrs = self.read_attr_lists()?;
                for (k, v) in attrs {
                    defaults.node.insert(k, v);
                }
                continue;
            }
            if self.is_ident_ci("edge") && matches!(self.peek_n(1), Some(Tok::LBracket)) {
                self.pos += 1;
                let attrs = self.read_attr_lists()?;
                for (k, v) in attrs {
                    defaults.edge.insert(k, v);
                }
                continue;
            }

            // Subgraph statement (may also be the LHS of an edge: `{ A B } -> C`)
            if self.is_ident_ci("subgraph") || matches!(self.peek(), Some(Tok::LBrace)) {
                let sg_nodes = self.parse_subgraph(&defaults, cur_cluster, depth)?;
                if matches!(self.peek(), Some(Tok::Arrow | Tok::Undir)) {
                    self.parse_edge_rhs(sg_nodes, &defaults, cur_cluster, depth)?;
                } else if let Some(ref mut out) = collected {
                    out.extend(sg_nodes);
                }
                continue;
            }

            // Key = Value graph/cluster attribute assignment: `rankdir = LR`
            if matches!(self.peek_n(1), Some(Tok::Eq)) {
                if let Some(k) = self.read_id() {
                    self.pos += 1; // consume '='
                    let v = self.read_id().unwrap_or_default();
                    let lk = k.to_ascii_lowercase();
                    if let Some(ci) = cur_cluster {
                        if let Some(cl) = self.clusters.get_mut(ci) {
                            insert_bounded_dot_attr(&mut cl.attrs, lk, v);
                        }
                    } else {
                        insert_bounded_dot_attr(&mut self.graph_attrs, lk, v);
                    }
                    continue;
                }
            }

            // Node statement or edge statement starting with node_id
            let Some(raw_id) = self.read_id() else {
                // Consume unparseable token to guarantee forward progress.
                self.pos += 1;
                continue;
            };
            self.skip_optional_port();
            let nid = self.ensure_node(&raw_id, &defaults, cur_cluster)?;
            if let Some(ref mut out) = collected {
                out.push(nid.clone());
            }

            if matches!(self.peek(), Some(Tok::Arrow | Tok::Undir)) {
                self.parse_edge_rhs(vec![nid], &defaults, cur_cluster, depth)?;
            } else if matches!(self.peek(), Some(Tok::LBracket)) {
                let attrs = self.read_attr_lists()?;
                if let Some(node) = self.nodes.get_mut(&nid) {
                    for (k, v) in attrs {
                        node.attrs.insert(k, v);
                    }
                }
            }
        }
        Ok(())
    }

    fn parse_subgraph(
        &mut self,
        parent_defaults: &ScopeDefaults,
        parent_cluster: Option<usize>,
        depth: usize,
    ) -> Result<Vec<String>, DotError> {
        if depth >= MAX_SUBGRAPH_DEPTH {
            return Err(DotError::Limit(format!(
                "subgraph nesting exceeds MAX_SUBGRAPH_DEPTH ({MAX_SUBGRAPH_DEPTH})"
            )));
        }
        let mut sg_name: Option<String> = None;
        if self.is_ident_ci("subgraph") {
            self.pos += 1;
            if !matches!(self.peek(), Some(Tok::LBrace)) {
                sg_name = self.read_id();
            }
        }
        if !matches!(self.peek(), Some(Tok::LBrace)) {
            // Bare `subgraph id` reference without body.
            return Ok(Vec::new());
        }
        self.pos += 1; // consume '{'

        let is_cluster = sg_name
            .as_deref()
            .is_some_and(|n| n.to_ascii_lowercase().starts_with("cluster"));
        let next_cluster = if is_cluster {
            if self.clusters.len() >= MAX_NODES {
                return Err(DotError::Limit(format!(
                    "clusters exceed MAX_NODES ({MAX_NODES})"
                )));
            }
            let cid = self.clusters.len();
            let raw_id = sg_name.unwrap_or_else(|| format!("cluster_{cid}"));
            if let Some(p) = parent_cluster {
                if let Some(pcl) = self.clusters.get_mut(p) {
                    pcl.members_clusters.push(cid);
                }
            }
            self.clusters.push(DotCluster {
                id: truncate_name(&raw_id),
                attrs: AttrMap::new(),
                depth,
                members_nodes: Vec::new(),
                members_clusters: Vec::new(),
            });
            Some(cid)
        } else {
            parent_cluster
        };

        let mut sg_nodes = Vec::new();
        self.parse_stmt_list(
            parent_defaults.clone(),
            next_cluster,
            depth + 1,
            Some(&mut sg_nodes),
        )?;
        if matches!(self.peek(), Some(Tok::RBrace)) {
            self.pos += 1;
        }
        Ok(sg_nodes)
    }

    fn parse_edge_rhs(
        &mut self,
        first_group: Vec<String>,
        defaults: &ScopeDefaults,
        cur_cluster: Option<usize>,
        depth: usize,
    ) -> Result<(), DotError> {
        let mut groups: Vec<Vec<String>> = vec![first_group];
        while matches!(self.peek(), Some(Tok::Arrow | Tok::Undir)) {
            self.pos += 1;
            let rhs_group = if self.is_ident_ci("subgraph") || matches!(self.peek(), Some(Tok::LBrace)) {
                self.parse_subgraph(defaults, cur_cluster, depth)?
            } else if let Some(raw_id) = self.read_id() {
                self.skip_optional_port();
                vec![self.ensure_node(&raw_id, defaults, cur_cluster)?]
            } else {
                break;
            };
            groups.push(rhs_group);
        }
        let mut attrs = defaults.edge.clone();
        if matches!(self.peek(), Some(Tok::LBracket)) {
            let local = self.read_attr_lists()?;
            for (k, v) in local {
                attrs.insert(k, v);
            }
        }
        for pair in groups.windows(2) {
            for src in &pair[0] {
                for dst in &pair[1] {
                    if self.edges.len() >= MAX_EDGES {
                        return Err(DotError::Limit(format!(
                            "edge count exceeds MAX_EDGES ({MAX_EDGES})"
                        )));
                    }
                    self.edges.push(DotEdge {
                        src: src.clone(),
                        dst: dst.clone(),
                        attrs: attrs.clone(),
                    });
                }
            }
        }
        Ok(())
    }
}

// ── Public Entry Point ───────────────────────────────────────────────────────

/// Parses a Graphviz DOT (`.dot`) file into a laid-out native [`Diagram`].
pub fn read(data: &[u8]) -> Result<(Diagram, Loaded), DotError> {
    let text = validate_text_input(data, MAX_INPUT_BYTES).map_err(|kind| match kind {
        "limit" => DotError::Limit(format!("input exceeds {} MiB", MAX_INPUT_BYTES >> 20)),
        "utf8" => DotError::InvalidUtf8,
        _ => DotError::ControlChar,
    })?;

    let mut loaded = Loaded::default();
    let toks = lex_dot(text, &mut loaded.report)?;
    if toks.is_empty() {
        return Err(DotError::Syntax("empty DOT graph".into()));
    }

    let mut p = Parser {
        toks: &toks,
        pos: 0,
        directed: true,
        graph_name: String::new(),
        graph_attrs: AttrMap::new(),
        node_order: Vec::new(),
        nodes: HashMap::new(),
        edges: Vec::new(),
        clusters: Vec::new(),
        report: &mut loaded.report,
    };

    if p.is_ident_ci("strict") {
        let _ = p.next();
    }
    if p.is_ident_ci("digraph") {
        p.directed = true;
        let _ = p.next();
    } else if p.is_ident_ci("graph") {
        p.directed = false;
        let _ = p.next();
    } else {
        return Err(DotError::Syntax("expected 'digraph' or 'graph' header".into()));
    }
    if !matches!(p.peek(), Some(Tok::LBrace)) {
        if let Some(name) = p.read_id() {
            p.graph_name = name;
        }
    }
    if !matches!(p.next(), Some(Tok::LBrace)) {
        return Err(DotError::Syntax("expected '{' to open DOT graph body".into()));
    }
    p.parse_stmt_list(ScopeDefaults::default(), None, 0, None)?;

    let dir = match p
        .graph_attrs
        .get("rankdir")
        .map(|s| s.trim().to_ascii_uppercase())
        .as_deref()
    {
        Some("LR") => LayoutDir::LeftToRight,
        Some("RL") => LayoutDir::RightToLeft,
        Some("BT") => LayoutDir::BottomToTop,
        _ => LayoutDir::TopToBottom,
    };

    let graph_title = p
        .graph_attrs
        .get("label")
        .cloned()
        .filter(|s| !s.is_empty())
        .or_else(|| (!p.graph_name.is_empty()).then(|| p.graph_name.clone()))
        .unwrap_or_else(|| "Graphviz Diagram".into());

    let directed = p.directed;
    let node_order = p.node_order;
    let nodes = p.nodes;
    let edges = p.edges;
    let clusters = p.clusters;
    let graph_name = p.graph_name;

    let mut doc = Diagram::new();
    doc.title = truncate_name(&graph_title);
    let mut page = Page::new(1, "Graph");
    doc.next_id = 2;

    let mut cluster_sids: Vec<ShapeId> = Vec::with_capacity(clusters.len());
    for _ in 0..clusters.len() {
        cluster_sids.push(doc.alloc_id());
    }
    let mut node_sids: HashMap<String, ShapeId> = HashMap::with_capacity(node_order.len());
    for nid in &node_order {
        node_sids.insert(nid.clone(), doc.alloc_id());
    }

    // Add cluster containers FIRST in top_level so they render behind their members.
    for (ci, cl) in clusters.iter().enumerate() {
        let sid = cluster_sids[ci];
        let mut members: Vec<ShapeId> = Vec::new();
        for &child_ci in &cl.members_clusters {
            if let Some(&cid) = cluster_sids.get(child_ci) {
                members.push(cid);
            }
        }
        for nid in &cl.members_nodes {
            if let Some(&cid) = node_sids.get(nid) {
                members.push(cid);
            }
        }
        let title_raw = cl
            .attrs
            .get("label")
            .cloned()
            .unwrap_or_else(|| cl.id.trim_start_matches("cluster_").to_string());
        let title = truncate_label(&normalize_label_breaks(&title_raw), MAX_LABEL_BYTES, &mut loaded.report);
        let style_flags = parse_dot_style(cl.attrs.get("style").map(String::as_str));
        let fill_ov = cl
            .attrs
            .get("fillcolor")
            .or_else(|| cl.attrs.get("bgcolor"))
            .and_then(|v| parse_color_value(v))
            .map(Fill::Solid);
        let stroke_col = cl.attrs.get("color").and_then(|v| parse_color_value(v));
        let stroke_ov = if stroke_col.is_some() || style_flags.dashed || style_flags.dotted || style_flags.bold || style_flags.rounded {
            Some(Stroke {
                color: Some(stroke_col.unwrap_or(Color::rgb(0x64, 0x74, 0x8B))),
                width_pt: if style_flags.bold { 2.0 } else { 1.0 },
                dash: if style_flags.dotted {
                    DashPattern::Dot
                } else if style_flags.dashed {
                    DashPattern::Dash
                } else {
                    DashPattern::Solid
                },
                rounding_in: if style_flags.rounded { 0.14 } else { 0.08 },
                ..Default::default()
            })
        } else {
            None
        };
        let tc = cl.attrs.get("fontcolor").and_then(|v| parse_color_value(v));
        let container = make_container_shape(sid, &cl.id, &title, cl.depth, members, fill_ov, stroke_ov, tc);
        page.add_shape(container);
    }

    // Add node shapes
    for nid in &node_order {
        let Some(node) = nodes.get(nid) else { continue };
        let Some(&sid) = node_sids.get(nid) else { continue };

        let shape_attr = node.attrs.get("shape").map(String::as_str).unwrap_or("ellipse");
        let (kind, is_record) = parse_dot_shape(shape_attr);
        let style_flags = parse_dot_style(node.attrs.get("style").map(String::as_str));

        let raw_label = node
            .attrs
            .get("label")
            .map(|l| expand_dot_label(l, &node.id, &graph_name))
            .unwrap_or_else(|| node.id.clone());
        let formatted_label = if is_record {
            format_record_label(&raw_label)
        } else {
            normalize_label_breaks(&raw_label)
        };
        let label = truncate_label(&formatted_label, MAX_LABEL_BYTES, &mut loaded.report);

        let fill_color = node
            .attrs
            .get("fillcolor")
            .and_then(|v| parse_color_value(v))
            .or_else(|| {
                style_flags
                    .filled
                    .then(|| node.attrs.get("color").and_then(|v| parse_color_value(v)))
                    .flatten()
            });
        let fill_ov = if style_flags.invis {
            Some(Fill::None)
        } else if let Some(fc) = fill_color {
            Some(Fill::Solid(fc))
        } else if style_flags.filled {
            Some(Fill::Solid(Color::rgb(0xE2, 0xE8, 0xF0)))
        } else {
            None
        };

        let stroke_col = node.attrs.get("color").and_then(|v| parse_color_value(v));
        let stroke_ov = if style_flags.invis || kind == NodeShapeKind::Plaintext {
            Some(Stroke::none())
        } else {
            Some(Stroke {
                color: Some(stroke_col.unwrap_or(Color::rgb(0x33, 0x41, 0x55))),
                width_pt: if style_flags.bold { 2.25 } else { 1.0 },
                dash: if style_flags.dotted {
                    DashPattern::Dot
                } else if style_flags.dashed {
                    DashPattern::Dash
                } else {
                    DashPattern::Solid
                },
                rounding_in: if style_flags.rounded || shape_attr.eq_ignore_ascii_case("Mrecord") {
                    0.14
                } else {
                    0.0
                },
                ..Default::default()
            })
        };
        let tc = node.attrs.get("fontcolor").and_then(|v| parse_color_value(v));
        let shape = build_node_shape(sid, &node.id, &label, kind, fill_ov, stroke_ov, tc);
        page.add_shape(shape);
    }

    // Add glued 1D Connector edges
    for e in &edges {
        let (Some(&src_id), Some(&dst_id)) = (node_sids.get(&e.src), node_sids.get(&e.dst)) else {
            continue;
        };
        let style_flags = parse_dot_style(e.attrs.get("style").map(String::as_str));
        let (begin_arrow, end_arrow) = match e.attrs.get("dir").map(|s| s.to_ascii_lowercase()).as_deref() {
            Some("both") => (4, 4),
            Some("none") => (0, 0),
            Some("back") => (4, 0),
            Some("forward") => (0, 4),
            _ => {
                if directed {
                    (0, 4)
                } else {
                    (0, 0)
                }
            }
        };
        let dash = if style_flags.dotted {
            DashPattern::Dot
        } else if style_flags.dashed {
            DashPattern::Dash
        } else {
            DashPattern::Solid
        };
        let width_pt = if style_flags.bold { 2.25 } else { 1.0 };
        let stroke_col = if style_flags.invis {
            None
        } else {
            e.attrs.get("color").and_then(|v| parse_color_value(v))
        };
        let tc = e.attrs.get("fontcolor").and_then(|v| parse_color_value(v));
        let lbl = e
            .attrs
            .get("label")
            .map(|l| truncate_label(&normalize_label_breaks(l), MAX_LABEL_BYTES, &mut loaded.report))
            .unwrap_or_default();

        let cid = doc.alloc_id();
        let (mut conn, cb, ce) = make_glued_connector(
            cid,
            src_id,
            dst_id,
            &lbl,
            dash,
            width_pt,
            begin_arrow,
            end_arrow,
            stroke_col,
            tc,
        );
        if style_flags.invis {
            conn.style.stroke = Some(Stroke::none());
        }
        page.add_shape(conn);
        page.connects.push(cb);
        page.connects.push(ce);
    }

    loaded.nodes = node_order.len() as u64;
    loaded.edges = edges.len() as u64;
    doc.pages = vec![page];
    apply_layout_and_fit(&mut doc, LayoutAlgorithm::Hierarchical(dir));
    loaded.pages = doc.pages.len() as u64;
    loaded.shapes = doc.pages.iter().map(|pg| pg.shapes.len() as u64).sum();
    Ok((doc, loaded))
}

#[derive(Debug, Default)]
struct DotStyleFlags {
    filled: bool,
    dashed: bool,
    dotted: bool,
    bold: bool,
    rounded: bool,
    invis: bool,
}

fn parse_dot_style(raw: Option<&str>) -> DotStyleFlags {
    let mut f = DotStyleFlags::default();
    let Some(s) = raw else { return f };
    for tok in s.split(',') {
        match tok.trim().to_ascii_lowercase().as_str() {
            "filled" => f.filled = true,
            "dashed" => f.dashed = true,
            "dotted" => f.dotted = true,
            "bold" => f.bold = true,
            "rounded" => f.rounded = true,
            "invis" => f.invis = true,
            _ => {}
        }
    }
    f
}

fn parse_dot_shape(shape: &str) -> (NodeShapeKind, bool) {
    match shape.trim().to_ascii_lowercase().as_str() {
        "box" | "rect" | "rectangle" | "square" | "folder" | "component" | "note" => {
            (NodeShapeKind::Rect, false)
        }
        "record" | "mrecord" => (NodeShapeKind::Rect, true),
        "diamond" | "mdiamond" => (NodeShapeKind::Diamond, false),
        "circle" | "doublecircle" | "point" => (NodeShapeKind::Circle, false),
        "ellipse" | "oval" => (NodeShapeKind::Ellipse, false),
        "cylinder" => (NodeShapeKind::Cylinder, false),
        "hexagon" => (NodeShapeKind::Hexagon, false),
        "parallelogram" | "trapezium" => (NodeShapeKind::Parallelogram, false),
        "plaintext" | "plain" | "none" => (NodeShapeKind::Plaintext, false),
        _ => (NodeShapeKind::Rounded, false),
    }
}

fn expand_dot_label(raw: &str, node_id: &str, graph_name: &str) -> String {
    let cap = MAX_LABEL_BYTES.saturating_add(16);
    let mut out = String::with_capacity(raw.len().min(cap));
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && out.len() < cap {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'N' => {
                    let avail = cap.saturating_sub(out.len());
                    let mut end = avail.min(node_id.len());
                    while end > 0 && !node_id.is_char_boundary(end) {
                        end -= 1;
                    }
                    out.push_str(&node_id[..end]);
                    i += 2;
                    continue;
                }
                b'G' => {
                    let avail = cap.saturating_sub(out.len());
                    let mut end = avail.min(graph_name.len());
                    while end > 0 && !graph_name.is_char_boundary(end) {
                        end -= 1;
                    }
                    out.push_str(&graph_name[..end]);
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(ch) = raw[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Converts Graphviz `record` syntax (`{<f0> Header | <f1> Field A | Field B}`) into clean readable lines.
fn format_record_label(raw: &str) -> String {
    let mut stripped = String::with_capacity(raw.len());
    let mut in_port = false;
    for ch in raw.chars() {
        match ch {
            '<' => in_port = true,
            '>' if in_port => in_port = false,
            '{' | '}' if !in_port => {}
            '|' if !in_port => stripped.push('\n'),
            _ if !in_port => stripped.push(ch),
            _ => {}
        }
    }
    let lines: Vec<&str> = stripped.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use officina_diagram::native::{read_diagram, write_diagram};

    #[test]
    fn dot_digraph_clusters_chained_edges_html_and_styles() {
        let src = br##"
        // System graph
        /* Multi-line
           block comment */
        # Preprocessor-style comment
        digraph Architecture {
            rankdir=LR;
            node [shape=box, style="filled,rounded", fillcolor=lightblue];
            edge [color="#334155"];

            subgraph cluster_core {
                label="Core Tier";
                style=dashed;
                A [label=<<b>API</b><br/>Gateway>, shape=box, fillcolor="#DBEAFE"];
                B [label="{<f0> Auth | <f1> Token}", shape=record];
                C [label="Check?", shape=diamond, fillcolor=lightyellow];
            }
            D [label="DB", shape=cylinder, fillcolor=lightgreen];
            E [label="Metrics", shape=hexagon, style="filled,bold"];
            A -> B -> C [label="req"];
            C -> D [label="ok", style=bold, dir=both];
            C -> E [label="log", style=dashed, dir=none];
        }
        "##;
        let (doc, loaded) = read(src).expect("parse dot digraph");
        assert_eq!(doc.title, "Architecture");
        assert_eq!(loaded.nodes, 5);
        assert_eq!(loaded.edges, 4);
        let p = &doc.pages[0];
        let cluster = p
            .shapes
            .iter()
            .find(|s| matches!(s.structure.kind, StructureKind::Container { .. }))
            .expect("cluster_core container");
        assert_eq!(cluster.structure.members.len(), 3);
        let a = p.shapes.iter().find(|s| s.name == "A").expect("node A");
        assert_eq!(a.text.plain_string(), "API\nGateway");
        assert_eq!(a.style.fill, Some(Fill::Solid(Color::rgb(0xDB, 0xEA, 0xFE))));
        let b = p.shapes.iter().find(|s| s.name == "B").expect("node B");
        assert_eq!(b.text.plain_string(), "Auth\nToken");

        let native = write_diagram(&doc, None).expect("write .odiagram");
        let rt = read_diagram(&native).expect("read .odiagram");
        assert_eq!(rt.pages[0].shapes.len(), p.shapes.len());
    }

    #[test]
    fn dot_adversarial_limits_and_unclosed_constructs() {
        assert_eq!(read(b"\xff\xfe digraph {}").unwrap_err(), DotError::InvalidUtf8);
        assert_eq!(read(b"digraph G { a\x00 -> b }").unwrap_err(), DotError::ControlChar);
        assert!(matches!(read(b"digraph G { /* unclosed"), Err(DotError::Syntax(_))));
        assert!(matches!(read(b"digraph G { a [label=\"unclosed] }"), Err(DotError::Syntax(_))));
        assert!(matches!(read(b"digraph G { a [label=<<b>unclosed] }"), Err(DotError::Syntax(_))));
        assert!(matches!(read(b"digraph G { a [label=<unclosed] }"), Err(DotError::Syntax(_))));

        // 40-deep nested subgraphs refused
        let mut deep = String::from("digraph G {\n");
        for i in 0..40 {
            deep.push_str(&format!("subgraph cluster_{i} {{\n"));
        }
        deep.push_str("a -> b;\n");
        for _ in 0..40 {
            deep.push_str("}\n");
        }
        deep.push_str("}\n");
        assert!(matches!(read(deep.as_bytes()), Err(DotError::Limit(_))));

        // 300k token bomb refused
        let mut bomb = String::from("digraph G {\n");
        for _ in 0..100_000 {
            bomb.push_str("a -> b;\n");
        }
        bomb.push_str("}\n");
        assert!(matches!(read(bomb.as_bytes()), Err(DotError::Limit(_))));
    }
}
