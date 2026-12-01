//! Accessibility checker for Write documents.

use std::sync::Arc;

use crate::docprops::clean_alt;
use crate::model::{TextDoc, OBJECT_CHAR};
use crate::ops::TextOp;

/// Severity level for an accessibility finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Error,
    Warning,
    Tip,
}

impl Severity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Error => "Error",
            Self::Warning => "Warning",
            Self::Tip => "Tip",
        }
    }
}

/// Kind of accessibility issue detected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueKind {
    MissingAltText,
    MissingTableHeader,
    MergedOrNestedTable,
    LowContrast,
    SkippedHeadingLevel,
    UnclearLinkText,
    MissingDocTitle,
}

/// One accessibility finding with location and remediation hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessibilityIssue {
    pub kind: IssueKind,
    pub severity: Severity,
    pub block: Option<usize>,
    pub offset: Option<u32>,
    pub summary: String,
    pub suggestion: String,
    /// `(block, byte_offset)` when clicking can edit alt text directly.
    pub object_target: Option<(usize, u32)>,
}

/// Audits `doc` for accessibility issues (pictures/shapes without alt text,
/// table header rows, merged/nested tables, colour contrast, skipped heading
/// levels, non-descriptive links, and missing document title).
pub fn audit(doc: &TextDoc) -> Vec<AccessibilityIssue> {
    let mut issues = Vec::new();

    if doc.props.title.trim().is_empty() {
        issues.push(AccessibilityIssue {
            kind: IssueKind::MissingDocTitle,
            severity: Severity::Tip,
            block: None,
            offset: None,
            summary: "Document title property is missing".into(),
            suggestion: "Set a Title in Document Properties so screen readers and PDF readers announce it.".into(),
            object_target: None,
        });
    }

    let mut last_heading_level: Option<u8> = None;
    let mut seen_tables = std::collections::HashSet::<u32>::new();
    let mut table_has_header = std::collections::HashMap::<u32, bool>::new();
    let mut table_first_block = std::collections::HashMap::<u32, usize>::new();
    let mut table_has_merge_or_nest = std::collections::HashSet::<u32>::new();

    for (bi, blk) in doc.blocks.iter().enumerate() {
        let Some(p) = blk.as_para() else { continue };
        let (pf, cf) = doc.styles.para_format(p.style, &p.props);

        // Skipped heading levels (e.g. Heading 1 -> Heading 3).
        if let Some(lvl) = pf.outline_level.filter(|&l| (1..=9).contains(&l)) {
            if let Some(prev) = last_heading_level {
                if lvl > prev + 1 {
                    issues.push(AccessibilityIssue {
                        kind: IssueKind::SkippedHeadingLevel,
                        severity: Severity::Tip,
                        block: Some(bi),
                        offset: Some(0),
                        summary: format!("Heading level skipped ({prev} → {lvl}) at paragraph {}", bi + 1),
                        suggestion: "Use sequential heading levels (H1, H2, H3...) for logical outline navigation.".into(),
                        object_target: None,
                    });
                }
            } else if lvl > 1 {
                issues.push(AccessibilityIssue {
                    kind: IssueKind::SkippedHeadingLevel,
                    severity: Severity::Tip,
                    block: Some(bi),
                    offset: Some(0),
                    summary: format!("First heading uses level {lvl} instead of level 1"),
                    suggestion: "Start document headings at Heading 1.".into(),
                    object_target: None,
                });
            }
            last_heading_level = Some(lvl);
        }

        // Table tracking (headers, merged cells, nested tables).
        if let Some(c) = p.props.cell {
            seen_tables.insert(c.table);
            table_first_block.entry(c.table).or_insert(bi);
            if c.row_look.header {
                table_has_header.insert(c.table, true);
            } else {
                table_has_header.entry(c.table).or_insert(false);
            }
            if c.span > 1 || c.merged_up || p.props.inner.is_some() {
                table_has_merge_or_nest.insert(c.table);
            }
        }

        // Alt text, non-descriptive links, and colour contrast per run.
        let cell_bg = p.props.cell.and_then(|c| c.look.shading.flatten());
        let para_bg = pf.shading.or(cell_bg).unwrap_or(0xFFFFFF);
        for (s, e, a) in p.spans() {
            if s >= e {
                continue;
            }
            let attr = doc.attrs.get(a);
            if attr.deleted.is_some() || attr.conflict.is_some() {
                continue;
            }
            if (attr.object.is_some() || attr.diagram.is_some()) && p.text[s as usize..e as usize].contains(OBJECT_CHAR) {
                let empty_alt = attr.alt.as_ref().is_none_or(|t| t.trim().is_empty());
                if empty_alt {
                    let what = if attr.diagram.is_some() {
                        "Diagram"
                    } else if attr.object.is_some_and(|o| o.shape) {
                        "Shape"
                    } else {
                        "Image"
                    };
                    issues.push(AccessibilityIssue {
                        kind: IssueKind::MissingAltText,
                        severity: Severity::Warning,
                        block: Some(bi),
                        offset: Some(s),
                        summary: format!("{what} missing alt text at paragraph {}", bi + 1),
                        suggestion: "Add descriptive alternative text or mark decorative.".into(),
                        object_target: Some((bi, s)),
                    });
                }
            }
            let run_fmt = doc.styles.char_format(&cf, attr);
            if let Some(uri) = &run_fmt.link {
                let label = p.text[s as usize..e as usize].trim();
                if is_unclear_link_label(label, uri) {
                    issues.push(AccessibilityIssue {
                        kind: IssueKind::UnclearLinkText,
                        severity: Severity::Tip,
                        block: Some(bi),
                        offset: Some(s),
                        summary: format!("Non-descriptive link text “{label}” at paragraph {}", bi + 1),
                        suggestion: "Use descriptive link text instead of generic phrases or raw URLs.".into(),
                        object_target: None,
                    });
                }
            }
            // Check visible text contrast (skip whitespace-only or invisible U+FFFC spans).
            let span_txt = &p.text[s as usize..e as usize];
            if !run_fmt.hidden && span_txt.chars().any(|c| !c.is_whitespace() && c != OBJECT_CHAR) {
                let bg = run_fmt.highlight.unwrap_or(para_bg);
                let ratio = contrast_ratio(run_fmt.color, bg);
                let large = run_fmt.size >= 36 || (run_fmt.bold && run_fmt.size >= 28);
                let min_ratio = if large { 3.0 } else { 4.5 };
                if ratio < min_ratio {
                    issues.push(AccessibilityIssue {
                        kind: IssueKind::LowContrast,
                        severity: Severity::Error,
                        block: Some(bi),
                        offset: Some(s),
                        summary: format!("Low text contrast ({ratio:.1}:1) at paragraph {}", bi + 1),
                        suggestion: format!("Increase contrast to at least {min_ratio:.1}:1."),
                        object_target: None,
                    });
                }
            }
        }
    }

    let mut tables: Vec<u32> = seen_tables.into_iter().collect();
    tables.sort_unstable();
    for tid in tables {
        let b = table_first_block.get(&tid).copied();
        if !table_has_header.get(&tid).copied().unwrap_or(false) {
            issues.push(AccessibilityIssue {
                kind: IssueKind::MissingTableHeader,
                severity: Severity::Warning,
                block: b,
                offset: Some(0),
                summary: format!("Table {} has no repeating header row", tid + 1),
                suggestion: "Mark the first row as a Table Header Row.".into(),
                object_target: None,
            });
        }
        if table_has_merge_or_nest.contains(&tid) {
            issues.push(AccessibilityIssue {
                kind: IssueKind::MergedOrNestedTable,
                severity: Severity::Warning,
                block: b,
                offset: Some(0),
                summary: format!("Table {} uses merged cells or nested tables", tid + 1),
                suggestion: "Avoid merged cells or nested tables where simple rows/columns work.".into(),
                object_target: None,
            });
        }
    }

    issues
}

fn is_unclear_link_label(label: &str, uri: &str) -> bool {
    let l = label.trim().to_ascii_lowercase();
    if matches!(l.as_str(), "click here" | "here" | "link" | "more" | "read more" | "this" | "url") {
        return true;
    }
    !l.is_empty() && (l == uri.trim().to_ascii_lowercase() || l.starts_with("http://") || l.starts_with("https://"))
}

fn contrast_ratio(fg: u32, bg: u32) -> f64 {
    let l1 = relative_luminance(fg);
    let l2 = relative_luminance(bg);
    let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (hi + 0.05) / (lo + 0.05)
}

fn relative_luminance(rgb: u32) -> f64 {
    let chan = |shift: u32| -> f64 {
        let c = ((rgb >> shift) & 0xFF) as f64 / 255.0;
        if c <= 0.03928 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * chan(16) + 0.7152 * chan(8) + 0.0722 * chan(0)
}

impl TextDoc {
    /// Ops setting accessibility alt text on an inline picture/shape at `(block, offset)`.
    pub fn set_object_alt_ops(&mut self, block: usize, offset: u32, alt: &str) -> Vec<TextOp> {
        let Some(p) = self.para(block) else { return Vec::new() };
        let Some((s, e, a)) = p.spans().find(|&(s, e, _)| offset >= s && offset < e) else {
            return Vec::new();
        };
        let mut attrs = self.attrs.get(a).clone();
        if attrs.object.is_none() && attrs.diagram.is_none() {
            return Vec::new();
        }
        let cleaned = clean_alt(alt);
        attrs.alt = if cleaned.is_empty() { None } else { Some(Arc::from(cleaned)) };
        let na = self.attrs.intern(attrs);
        if na == a {
            return Vec::new();
        }
        vec![TextOp::Restyle { block: block as u32, start: s, end: e, runs: vec![(s, na)] }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CharAttrs, ObjectRef};
    use officina_core::history::Op;

    #[test]
    fn accessibility_detects_issues_and_fixes_alt_text() {
        let mut d = TextDoc::new();
        d.blocks.remove(0);
        let h3 = d.styles.by_name("Heading 3").unwrap();
        d.push_para("Subheading", h3, vec![]);
        let pic = d.attrs.intern(CharAttrs {
            object: Some(ObjectRef { image: 0, width: 1440, height: 1440, float: None, shape: false }),
            ..Default::default()
        });
        let low = d.attrs.intern(CharAttrs { color: Some(0xEEEEEE), ..Default::default() });
        let lnk = d.attrs.intern(CharAttrs { link: Some("https://example.com".into()), ..Default::default() });
        d.push_para("\u{FFFC} light click here", 0, vec![(0, pic), (3, low), (9, lnk)]);

        let found = audit(&d);
        assert!(found.iter().any(|i| i.kind == IssueKind::MissingDocTitle));
        assert!(found.iter().any(|i| i.kind == IssueKind::SkippedHeadingLevel));
        assert!(found.iter().any(|i| i.kind == IssueKind::MissingAltText));
        assert!(found.iter().any(|i| i.kind == IssueKind::LowContrast));
        assert!(found.iter().any(|i| i.kind == IssueKind::UnclearLinkText));

        let ops = d.set_object_alt_ops(1, 0, "Quarterly revenue chart");
        for op in ops {
            op.apply(&mut d);
        }
        let after = audit(&d);
        assert!(!after.iter().any(|i| i.kind == IssueKind::MissingAltText));
    }
}
