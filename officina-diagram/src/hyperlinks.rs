//! Safe hyperlink resolution and undoable hyperlink editing for diagram shapes.
//!
//! Enforces a strict URI scheme allowlist (`https://`, `http://`, `mailto:`),
//! rejects `javascript:`, `file:`, `data:`, whitespace, control characters, and
//! oversized strings (> [`MAX_HYPERLINK_BYTES`]), and resolves internal Visio
//! `SubAddress` links case-insensitively against foreground pages.

use crate::model::{Diagram, Hyperlink, ShapeId};
use crate::ops::DiagramOp;

/// Hard maximum byte length for a hyperlink address, sub-address, or description (`4 KiB`).
pub const MAX_HYPERLINK_BYTES: usize = 4_096;

/// Resolved, validated destination of a shape [`Hyperlink`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HyperlinkTarget {
    /// Internal jump to a foreground page in the same [`Diagram`].
    InternalPage {
        page_idx: usize,
        page_name: String,
    },
    /// Validated external URI (`https://`, `http://`, or `mailto:`).
    ExternalUrl(String),
}

/// Returns `true` iff `raw` is a safe external URL (`https://`, `http://`, or `mailto:`),
/// non-empty after the scheme, `<= MAX_HYPERLINK_BYTES`, and free of whitespace and control
/// characters.
pub fn is_safe_external_url(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > MAX_HYPERLINK_BYTES {
        return false;
    }
    if raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let lower = raw.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("https://") {
        !rest.is_empty()
    } else if let Some(rest) = lower.strip_prefix("http://") {
        !rest.is_empty()
    } else if let Some(rest) = lower.strip_prefix("mailto:") {
        !rest.is_empty()
    } else {
        false
    }
}

/// Resolves a Visio `SubAddress` string case-insensitively to a foreground page index
/// and canonical page name.
fn resolve_internal_page(doc: &Diagram, sub_address: &str) -> Option<(usize, String)> {
    if sub_address.is_empty()
        || sub_address.len() > MAX_HYPERLINK_BYTES
        || sub_address.chars().any(char::is_control)
    {
        return None;
    }
    let trimmed = sub_address.trim();
    if trimmed.is_empty() {
        return None;
    }

    // 1. Direct case-insensitive match against foreground pages.
    for (idx, page) in doc.pages.iter().enumerate() {
        if !page.is_background && page.name.eq_ignore_ascii_case(trimmed) {
            return Some((idx, page.name.clone()));
        }
    }

    // 2. Visio `<PageName>/<SubTarget>` form (e.g., `"Page-2/Shape.4"`).
    if let Some((page_part, _)) = trimmed.split_once('/') {
        let page_part = page_part.trim();
        if !page_part.is_empty() {
            for (idx, page) in doc.pages.iter().enumerate() {
                if !page.is_background && page.name.eq_ignore_ascii_case(page_part) {
                    return Some((idx, page.name.clone()));
                }
            }
        }
    }

    None
}

/// Resolves a shape [`Hyperlink`] to a safe [`HyperlinkTarget`], or `None` if empty,
/// dangling, oversized, or disallowed by the URI allowlist.
///
/// Internal `sub_address` links to foreground pages take precedence over `address`
/// (matching Visio's `<SubAddress>` priority for same-document jumps); external URLs
/// must strictly match `https://`, `http://`, or `mailto:`.
pub fn resolve_hyperlink(doc: &Diagram, link: &Hyperlink) -> Option<HyperlinkTarget> {
    if !link.sub_address.is_empty() {
        if let Some((page_idx, page_name)) = resolve_internal_page(doc, &link.sub_address) {
            return Some(HyperlinkTarget::InternalPage { page_idx, page_name });
        }
        // A non-empty `sub_address` that fails to resolve should not silently
        // fall through unless a valid external `address` was also supplied.
    }

    if is_safe_external_url(&link.address) {
        return Some(HyperlinkTarget::ExternalUrl(link.address.clone()));
    }

    None
}

/// Builds an atomic, undoable [`DiagramOp`] transaction setting (or replacing the
/// primary) hyperlink on `shape_id` on `doc.pages[page_idx]`.
///
/// Validates bounds (`<= MAX_HYPERLINK_BYTES`), rejects control characters, and
/// enforces the strict `https://`/`http://`/`mailto:` allowlist on non-empty `address`.
pub fn set_shape_hyperlink_ops(
    doc: &Diagram,
    page_idx: usize,
    shape_id: ShapeId,
    address: String,
    sub_address: String,
    description: String,
) -> Result<Vec<DiagramOp>, String> {
    let Some(page) = doc.pages.get(page_idx) else {
        return Err(format!("page index {page_idx} out of bounds"));
    };
    let Some(shape) = page.shape(shape_id) else {
        return Err(format!("shape {shape_id} not found on page {page_idx}"));
    };

    if address.len() > MAX_HYPERLINK_BYTES {
        return Err(format!(
            "hyperlink address exceeds MAX_HYPERLINK_BYTES ({} > {MAX_HYPERLINK_BYTES})",
            address.len()
        ));
    }
    if sub_address.len() > MAX_HYPERLINK_BYTES {
        return Err(format!(
            "hyperlink sub_address exceeds MAX_HYPERLINK_BYTES ({} > {MAX_HYPERLINK_BYTES})",
            sub_address.len()
        ));
    }
    if description.len() > MAX_HYPERLINK_BYTES {
        return Err(format!(
            "hyperlink description exceeds MAX_HYPERLINK_BYTES ({} > {MAX_HYPERLINK_BYTES})",
            description.len()
        ));
    }
    if description.chars().any(char::is_control) {
        return Err("hyperlink description contains control characters".into());
    }
    if sub_address.chars().any(char::is_control) {
        return Err("hyperlink sub_address contains control characters".into());
    }

    let sub_trimmed = sub_address.trim();
    if address.is_empty() && sub_trimmed.is_empty() {
        return Err("hyperlink requires either address or sub_address".into());
    }
    if !address.is_empty() && !is_safe_external_url(&address) {
        return Err(
            "hyperlink address must be a valid https://, http://, or mailto: URL without whitespace or control characters"
                .into(),
        );
    }

    let entry = Hyperlink {
        name: "Row_1".into(),
        description,
        address,
        sub_address: sub_trimmed.to_string(),
        new_window: false,
    };

    let mut updated = shape.clone();
    if updated.hyperlinks.is_empty() {
        updated.hyperlinks.push(entry);
    } else {
        updated.hyperlinks[0] = entry;
    }

    Ok(vec![DiagramOp::SetShape {
        page_id: page.id,
        shape: Box::new(updated),
    }])
}

/// Builds an atomic, undoable [`DiagramOp`] transaction clearing all hyperlinks from
/// `shape_id` on `doc.pages[page_idx]`.
pub fn clear_shape_hyperlink_ops(
    doc: &Diagram,
    page_idx: usize,
    shape_id: ShapeId,
) -> Result<Vec<DiagramOp>, String> {
    let Some(page) = doc.pages.get(page_idx) else {
        return Err(format!("page index {page_idx} out of bounds"));
    };
    let Some(shape) = page.shape(shape_id) else {
        return Err(format!("shape {shape_id} not found on page {page_idx}"));
    };
    if shape.hyperlinks.is_empty() {
        return Ok(Vec::new());
    }

    let mut updated = shape.clone();
    updated.hyperlinks.clear();
    Ok(vec![DiagramOp::SetShape {
        page_id: page.id,
        shape: Box::new(updated),
    }])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Page, Shape};

    #[test]
    fn external_url_allowlist_and_hostile_rejections() {
        assert!(is_safe_external_url("https://example.com/path?a=1&b=2#frag"));
        assert!(is_safe_external_url("HTTP://EXAMPLE.ORG/doc"));
        assert!(is_safe_external_url("mailto:user@example.com"));
        assert!(is_safe_external_url("https://en.wikipedia.org/wiki/Rust_(lang)"));

        // Refused schemes & hostile inputs.
        assert!(!is_safe_external_url(""));
        assert!(!is_safe_external_url("https://"));
        assert!(!is_safe_external_url("http://"));
        assert!(!is_safe_external_url("mailto:"));
        assert!(!is_safe_external_url("javascript:alert(1)"));
        assert!(!is_safe_external_url("JavaScript:alert(1)"));
        assert!(!is_safe_external_url("file:///etc/passwd"));
        assert!(!is_safe_external_url("data:text/html,<script>alert(1)</script>"));
        assert!(!is_safe_external_url("https://example.com/with space"));
        assert!(!is_safe_external_url("https://example.com/line\nbreak"));
        assert!(!is_safe_external_url("https://example.com/cr\rbreak"));
        assert!(!is_safe_external_url("https://example.com/tab\there"));
        assert!(!is_safe_external_url("https://example.com/nul\0byte"));
        let too_long = format!("https://example.com/{}", "a".repeat(MAX_HYPERLINK_BYTES));
        assert!(!is_safe_external_url(&too_long));
    }

    #[test]
    fn internal_page_match_is_case_insensitive_and_skips_backgrounds() {
        let mut doc = Diagram::new();
        doc.pages[0].name = "Overview".into();
        let mut bg = Page::new(2, "Details");
        bg.is_background = true;
        doc.pages.push(bg);
        let fg2 = Page::new(3, "Details");
        doc.pages.push(fg2);

        let link = Hyperlink {
            sub_address: "details".into(),
            ..Default::default()
        };
        assert_eq!(
            resolve_hyperlink(&doc, &link),
            Some(HyperlinkTarget::InternalPage {
                page_idx: 2,
                page_name: "Details".into(),
            })
        );

        // Background-only name must not resolve.
        doc.pages.pop();
        assert_eq!(resolve_hyperlink(&doc, &link), None);

        // Shape::new_rect sanity
        doc.pages[0].add_shape(Shape::new_rect(10, 1.0, 1.0, 2.0, 1.0));
        assert!(set_shape_hyperlink_ops(
            &doc,
            0,
            10,
            "javascript:void(0)".into(),
            String::new(),
            "bad".into()
        )
        .is_err());
    }
}
