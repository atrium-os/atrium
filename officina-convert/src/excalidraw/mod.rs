//! Bidirectional Excalidraw v2 (`.excalidraw`) JSON importer and exporter.
//!
//! `read` compiles ONLY under `feature = "read"` (inside the sandboxed
//! `officina-convert` worker, with a pure-Rust bounded recursive-descent JSON
//! parser and zero external parser dependencies). `write` compiles
//! unconditionally under `--no-default-features` using a pure-Rust RFC 8259
//! JSON emitter so `atrium-diagram` pulls zero Excalidraw JSON parser code.

use std::fmt;

#[cfg(feature = "read")]
pub mod read;
pub mod write;

#[cfg(feature = "read")]
pub use read::{read, Loaded};
pub use write::{write, write_page};

/// Canonical Excalidraw MIME type.
pub const MIME_EXCALIDRAW: &str = "application/vnd.excalidraw+json";

/// CSS pixels per inch used to convert between Excalidraw pixels and Visio inches.
pub const PX_PER_IN: f64 = 96.0;

/// Maximum accepted raw `.excalidraw` input payload size (16 MiB).
pub const MAX_EXCALIDRAW_BYTES: usize = 16 << 20;

/// Maximum JSON container (`{}` / `[]`) nesting depth accepted by the reader.
pub const MAX_JSON_DEPTH: usize = 32;

/// Maximum total JSON tokens scanned by the reader.
pub const MAX_JSON_TOKENS: usize = 1_000_000;

/// Maximum total elements scanned in `"elements"` (including deleted entries).
pub const MAX_ELEMENTS: usize = 4_000;

/// Maximum `[x, y]` points accepted on any single `arrow`, `line`, or `freedraw` element.
pub const MAX_POINTS_PER_ELEMENT: usize = 2_048;

/// Maximum UTF-8 byte length kept for a single element's text payload (8 KiB).
pub const MAX_TEXT_BYTES: usize = 8_192;

/// Maximum emitted `.excalidraw` JSON byte size produced by the writer (16 MiB).
pub const MAX_EXPORT_BYTES: usize = 16 << 20;

/// Maximum coordinate magnitude (CSS pixels) accepted on input.
pub(crate) const MAX_COORD_PX: f64 = 1e7;

/// ShapeSheet `User.*` page cell storing Excalidraw `appState.viewBackgroundColor`.
pub(crate) const CELL_EXCALIDRAW_BG: &str = "User.ExcalidrawBackground";

/// ShapeSheet `User.*` shape cell tagging Excalidraw-specific element types (e.g. `"freedraw"`).
pub(crate) const CELL_EXCALIDRAW_TYPE: &str = "User.ExcalidrawType";

/// ShapeSheet `User.*` shape cell preserving Excalidraw `groupIds` across round-trips.
pub(crate) const CELL_EXCALIDRAW_GROUPS: &str = "User.ExcalidrawGroupIds";

/// Error returned by `.excalidraw` reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExcalidrawError {
    InvalidUtf8,
    ControlChar,
    Json(String),
    Bad(String),
    Limit(String),
}

impl fmt::Display for ExcalidrawError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExcalidrawError::InvalidUtf8 => write!(f, "Excalidraw input is not valid UTF-8"),
            ExcalidrawError::ControlChar => {
                write!(f, "Excalidraw input contains disallowed NUL or control characters")
            }
            ExcalidrawError::Json(e) => write!(f, "damaged Excalidraw JSON: {e}"),
            ExcalidrawError::Bad(e) => write!(f, "not an Excalidraw diagram this can read: {e}"),
            ExcalidrawError::Limit(e) => write!(f, "Excalidraw limit exceeded: {e}"),
        }
    }
}

impl std::error::Error for ExcalidrawError {}

/// Maps an Excalidraw arrowhead name (`"arrow"`, `"triangle"`, `"dot"`, etc.)
/// to a Visio arrowhead index (`0..=45`). Returns `None` for unrecognized names
/// so the reader can fall back and record a `Report` note.
pub(crate) fn excalidraw_arrow_to_visio(name: &str) -> Option<u8> {
    match name.trim().to_ascii_lowercase().as_str() {
        "" | "none" => Some(0),
        "arrow" => Some(1),
        "triangle" => Some(4),
        "triangle_outline" => Some(16),
        "bar" => Some(9),
        "dot" | "circle" => Some(10),
        "circle_outline" => Some(20),
        "diamond" => Some(11),
        "diamond_outline" => Some(22),
        "crowfoot_one" => Some(24),
        "crowfoot_many" => Some(26),
        "crowfoot_one_or_many" => Some(27),
        _ => None,
    }
}

/// Maps a Visio arrowhead index (`0..=45`) to an Excalidraw v2 arrowhead name,
/// or `None` for `0` (no arrowhead -> JSON `null`).
pub(crate) fn visio_arrow_to_excalidraw(arrow: u8) -> Option<&'static str> {
    match arrow {
        0 => None,
        1 | 12 | 14 | 19 | 35 => Some("arrow"),
        2 | 3 | 4 | 5 | 6 | 7 | 8 | 13 | 31 | 33 | 36 => Some("triangle"),
        15 | 16 | 17 | 18 | 32 | 34 | 37 => Some("triangle_outline"),
        9 | 23 | 42 => Some("bar"),
        10 | 38 | 45 => Some("dot"),
        20 | 39 => Some("circle_outline"),
        11 | 30 | 40 | 43 => Some("diamond"),
        21 | 22 | 41 | 44 => Some("diamond_outline"),
        24 | 25 | 28 => Some("crowfoot_one"),
        26 | 29 => Some("crowfoot_many"),
        27 => Some("crowfoot_one_or_many"),
        _ => Some("arrow"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use officina_diagram::model::{Diagram, Page, Shape, ShapeText};

    #[test]
    fn arrowhead_mappings_round_trip() {
        for arrow in [0u8, 1, 4, 9, 10, 11, 16, 20, 22, 24, 26, 27] {
            let ex = visio_arrow_to_excalidraw(arrow);
            let back = match ex {
                None => Some(0),
                Some(name) => excalidraw_arrow_to_visio(name),
            };
            assert_eq!(back, Some(arrow), "arrow {arrow} -> {ex:?} -> {back:?}");
        }
    }

    #[test]
    fn writer_emits_valid_excalidraw_v2_json() {
        let mut doc = Diagram::new();
        let mut p = Page::new(1, "Board");
        let mut s = Shape::new_rect(1, 1.0, 2.0, 2.0, 1.0);
        s.text = ShapeText::plain("Hello \"World\"\nLine 2");
        p.add_shape(s);
        doc.pages = vec![p];
        let bytes = write(&doc).unwrap();
        let json = std::str::from_utf8(&bytes).unwrap();
        assert!(json.contains("\"type\": \"excalidraw\""));
        assert!(json.contains("\"version\": 2"));
        assert!(json.contains("\"source\": \"atrium-diagram\""));
        assert!(json.contains("\"viewBackgroundColor\": \"#ffffff\""));
        assert!(json.contains("\"files\": {}"));
        assert!(json.contains("Hello \\\"World\\\"\\nLine 2"));
    }

    #[cfg(feature = "read")]
    #[test]
    fn read_write_minimal_round_trip() {
        let mut doc = Diagram::new();
        let mut p = Page::new(1, "Board");
        let mut s = Shape::new_rect(1, 1.0, 2.0, 2.0, 1.0);
        s.text = ShapeText::plain("Gateway\nTLS 1.3");
        p.add_shape(s);
        doc.pages = vec![p];
        let bytes = write(&doc).unwrap();
        let (rt, loaded) = read(&bytes).unwrap();
        assert_eq!(loaded.pages, 1);
        assert_eq!(loaded.shapes, 1);
        assert_eq!(rt.pages[0].shapes[0].text.plain_string(), "Gateway\nTLS 1.3");
    }

    #[test]
    fn writer_clamps_extreme_finite_floats_without_emitting_inf() {
        let mut doc = Diagram::new();
        let mut p = Page::new(1, "Extreme");
        let mut s = Shape::new_rect(1, 1.0, 2.0, 2.0, 1.0);
        s.xform.pin_x = 1e303;
        s.xform.pin_y = -1e303;
        s.xform.angle = 1e304;
        p.add_shape(s);
        doc.pages = vec![p];
        let bytes = write(&doc).unwrap();
        let json = std::str::from_utf8(&bytes).unwrap();
        assert!(!json.contains("inf") && !json.contains("Inf") && !json.contains("NaN"), "{json}");
        #[cfg(feature = "read")]
        {
            let (rt, _) = read(&bytes).unwrap();
            assert_eq!(rt.pages[0].shapes.len(), 1);
        }
    }

    #[cfg(feature = "read")]
    #[test]
    fn verifier_w10_regressions_padded_oversized_link_and_bound_text_link_precedence() {
        // 1. Oversized link padded with leading whitespace (4,113 bytes) must be rejected,
        //    not truncated-then-trimmed into a <= 4,096-byte URL.
        let padded_oversized = format!("   https://example.com/{}", "a".repeat(4090));
        let src_over = format!(
            "{{\"type\":\"excalidraw\",\"version\":2,\"elements\":[\
               {{\"id\":\"r1\",\"type\":\"rectangle\",\"x\":0,\"y\":0,\"width\":100,\"height\":50,\"link\":\"{padded_oversized}\"}}\
             ]}}"
        );
        let (doc_over, loaded_over) = read(src_over.as_bytes()).unwrap();
        assert!(doc_over.pages[0].shapes[0].hyperlinks.is_empty());
        let over_lines = loaded_over.report.lines();
        assert!(over_lines.iter().any(|l| l.starts_with("inert\t1\t")), "{over_lines:?}");
        assert!(!over_lines.iter().any(|l| l.contains("example.com")), "{over_lines:?}");

        // 2. Parent link takes precedence over bound text link, and hostile link on bound
        //    text still records Kind::Inert even when parent already has a safe link.
        let src_prec = r##"{
  "type": "excalidraw",
  "version": 2,
  "elements": [
    { "id": "p1", "type": "rectangle", "x": 0, "y": 0, "width": 120, "height": 60, "link": "https://parent.example.org/p1" },
    { "id": "t1", "type": "text", "x": 10, "y": 20, "width": 100, "height": 20, "text": "BothSafe", "containerId": "p1", "link": "https://child.example.org/c1" },
    { "id": "p2", "type": "rectangle", "x": 160, "y": 0, "width": 120, "height": 60, "link": "https://parent.example.org/p2" },
    { "id": "t2", "type": "text", "x": 170, "y": 20, "width": 100, "height": 20, "text": "HostileChild", "containerId": "p2", "link": "javascript:alert(9)" },
    { "id": "p3", "type": "rectangle", "x": 320, "y": 0, "width": 120, "height": 60, "link": null },
    { "id": "t3", "type": "text", "x": 330, "y": 20, "width": 100, "height": 20, "text": "ChildFallback", "containerId": "p3", "link": "https://fallback.example.org/f3" }
  ]
}"##;
        let (doc_p, loaded_p) = read(src_prec.as_bytes()).unwrap();
        let sh1 = doc_p.pages[0].shapes.iter().find(|s| s.text.plain_string() == "BothSafe").unwrap();
        assert_eq!(sh1.hyperlinks.len(), 1);
        assert_eq!(sh1.hyperlinks[0].address, "https://parent.example.org/p1");

        let sh2 = doc_p.pages[0].shapes.iter().find(|s| s.text.plain_string() == "HostileChild").unwrap();
        assert_eq!(sh2.hyperlinks.len(), 1);
        assert_eq!(sh2.hyperlinks[0].address, "https://parent.example.org/p2");
        let p_lines = loaded_p.report.lines();
        assert!(p_lines.iter().any(|l| l.starts_with("inert\t1\t")), "{p_lines:?}");
        assert!(!p_lines.iter().any(|l| l.contains("javascript:") || l.contains("alert(9)")), "{p_lines:?}");

        let sh3 = doc_p.pages[0].shapes.iter().find(|s| s.text.plain_string() == "ChildFallback").unwrap();
        assert_eq!(sh3.hyperlinks.len(), 1);
        assert_eq!(sh3.hyperlinks[0].address, "https://fallback.example.org/f3");
    }
}
