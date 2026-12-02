//! draw.io / diagrams.net (`.drawio` `mxfile`) in and out
//! (`docs/spec/officina-diagram.md` §4.1, §4.3).
//!
//! `read` compiles only under `feature = "read"` (inside the sandboxed
//! `officina-convert` worker). `write` compiles unconditionally with zero XML
//! or image parsers so `atrium-diagram` can link `officina-convert` with
//! `default-features = false`.

use std::fmt;

#[cfg(feature = "read")]
pub mod read;
pub mod write;

#[cfg(feature = "read")]
pub use read::{read, Loaded};
pub use write::{write, write_compressed};

/// Error returned by `.drawio` reading or bounded compressed writing.
#[derive(Debug)]
pub enum DrawioError {
    Xml(String),
    Bad(String),
    Limit(String),
}

impl fmt::Display for DrawioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DrawioError::Xml(e) => write!(f, "damaged draw.io XML: {e}"),
            DrawioError::Bad(e) => write!(f, "not a draw.io diagram this can read: {e}"),
            DrawioError::Limit(e) => write!(f, "draw.io limit exceeded: {e}"),
        }
    }
}

impl std::error::Error for DrawioError {}

/// Canonical draw.io / diagrams.net MIME type.
pub const MIME_DRAWIO: &str = "application/vnd.jgraph.mxfile";

/// CSS pixels per inch used by draw.io / mxGraph coordinates.
pub const PX_PER_IN: f64 = 96.0;

/// Maximum raw `.drawio` input byte size accepted by the reader (64 MiB).
pub const MAX_DRAWIO_INPUT_BYTES: usize = 64 << 20;

/// Maximum decompressed `<mxGraphModel>` payload size per `<diagram>` (32 MiB).
pub const MAX_DRAWIO_MODEL_BYTES: usize = 32 << 20;

/// Maximum inflation ratio allowed for compressed `<diagram>` payloads (defends against deflate bombs).
pub const MAX_INFLATE_RATIO: usize = 1_000;

/// Maximum byte length of a single cell's `style` attribute parsed.
pub const MAX_STYLE_BYTES: usize = 65_536;

/// Maximum semicolon-delimited key/value entries parsed from one `style` attribute.
pub const MAX_STYLE_ENTRIES: usize = 256;

/// Maximum manual waypoints accepted on one connector.
pub const MAX_WAYPOINTS: usize = 1_024;

/// Maximum magnitude (in CSS pixels) accepted for a single geometry coordinate or dimension.
pub const MAX_COORD_PX: f64 = 1e7;

/// ShapeSheet `User.*` cell storing page background color (e.g. `"#ffffff"` or `"none"`).
pub(crate) const CELL_DRAWIO_BG: &str = "User.DrawioBackground";

/// ShapeSheet `User.*` cell preserving draw.io shape hints without a 1:1 OOXML preset (e.g. `"actor"`).
pub(crate) const CELL_DRAWIO_SHAPE: &str = "User.DrawioShape";

/// ShapeSheet `User.*` cell preserving swimlane header height in pixels.
pub(crate) const CELL_DRAWIO_SWIMLANE: &str = "User.DrawioSwimlane";

/// Maps a Visio arrowhead index (`0..=45`) to a draw.io arrow name and `fill` flag (`true` = filled).
pub(crate) fn visio_arrow_to_drawio(arrow: u8) -> (&'static str, bool) {
    match arrow {
        0 => ("none", false),
        1 | 12 | 14 | 19 | 35 => ("open", false),
        2 => ("blockThin", true),
        3 | 6 => ("classic", true),
        4 | 7 | 8 | 31 | 36 => ("block", true),
        5 | 13 => ("classicThin", true),
        9 | 23 | 42 => ("dash", false),
        10 | 38 | 45 => ("oval", true),
        11 | 40 | 43 => ("diamond", true),
        15 => ("blockThin", false),
        16 | 18 | 32 | 37 => ("block", false),
        17 => ("classicThin", false),
        20 | 39 => ("oval", false),
        21 => ("box", false),
        22 | 41 | 44 => ("diamond", false),
        24 => ("ERone", false),
        25 => ("ERmandOne", false),
        26 => ("ERmany", false),
        27 => ("ERoneToMany", false),
        28 => ("ERzeroToOne", false),
        29 => ("ERzeroToMany", false),
        30 => ("box", true),
        33 => ("doubleBlock", true),
        34 => ("doubleBlock", false),
        _ => ("classic", true),
    }
}

/// Maps a draw.io arrow name + fill flag (`true` = filled) to a Visio arrowhead index (`0..=45`).
/// Returns `None` for unrecognized names so the caller can fall back and record a `Report` note.
pub(crate) fn drawio_arrow_to_visio(name: &str, filled: bool) -> Option<u8> {
    match name.trim().to_ascii_lowercase().as_str() {
        "" | "none" => Some(0),
        "open" | "openthin" | "openasync" => Some(1),
        "classic" => Some(if filled { 3 } else { 16 }),
        "classicthin" => Some(if filled { 5 } else { 17 }),
        "block" => Some(if filled { 4 } else { 16 }),
        "blockthin" => Some(if filled { 2 } else { 15 }),
        "async" => Some(if filled { 7 } else { 19 }),
        "diamond" | "diamondthin" => Some(if filled { 11 } else { 22 }),
        "oval" | "circle" | "circleplus" => Some(if filled { 10 } else { 20 }),
        "box" | "base" => Some(if filled { 30 } else { 21 }),
        "cross" | "dash" => Some(9),
        "erone" => Some(24),
        "ermandone" => Some(25),
        "ermany" => Some(26),
        "eronetomany" => Some(27),
        "erzerotoone" => Some(28),
        "erzerotomany" => Some(29),
        "doubleblock" => Some(if filled { 33 } else { 34 }),
        "halfcircle" => Some(20),
        _ => None,
    }
}

/// Maps a Visio arrow size index (`0..=6`) to a draw.io pixel size (`startSize`/`endSize`).
pub(crate) fn visio_arrow_size_to_px(size_id: u8) -> u32 {
    match size_id {
        0 => 4,
        1 => 5,
        2 => 6,
        3 => 8,
        4 => 10,
        5 => 14,
        _ => 18,
    }
}

/// Maps a draw.io arrow pixel size (`startSize`/`endSize`) to a Visio arrow size index (`0..=6`).
pub(crate) fn drawio_arrow_size_to_visio(px: f64) -> u8 {
    if !px.is_finite() || px <= 4.5 {
        0
    } else if px <= 5.5 {
        1
    } else if px <= 7.0 {
        2
    } else if px <= 9.5 {
        3
    } else if px <= 12.5 {
        4
    } else if px <= 16.5 {
        5
    } else {
        6
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use officina_diagram::model::{Diagram, Page, Shape, ShapeText};

    #[test]
    fn arrow_and_size_mappings_round_trip() {
        for arrow in [0u8, 1, 2, 3, 4, 5, 9, 10, 11, 15, 16, 17, 20, 21, 22, 24, 25, 26, 27, 28, 29, 30, 33, 34] {
            let (name, filled) = visio_arrow_to_drawio(arrow);
            let back = drawio_arrow_to_visio(name, filled);
            assert_eq!(back, Some(arrow), "arrow {arrow} -> ({name}, {filled}) -> {back:?}");
        }
        for sz in 0u8..=6 {
            let px = visio_arrow_size_to_px(sz);
            assert_eq!(drawio_arrow_size_to_visio(px as f64), sz, "size {sz} -> {px}");
        }
    }

    #[test]
    fn writer_emits_valid_uncompressed_mxfile() {
        let mut doc = Diagram::new();
        let mut p = Page::new(1, "Tab 1");
        let mut s = Shape::new_rect(1, 1.0, 2.0, 2.0, 1.0);
        s.text = ShapeText::plain("Hello & <World>");
        p.add_shape(s);
        doc.pages = vec![p];
        let bytes = write(&doc, Vec::new()).unwrap();
        let xml = std::str::from_utf8(&bytes).unwrap();
        assert!(xml.contains("<mxfile host=\"Atrium Officina Diagram\">"));
        assert!(xml.contains("name=\"Tab 1\""));
        assert!(xml.contains("Hello &amp;amp; &amp;lt;World&amp;gt;"));
    }

    #[test]
    fn writer_compressed_emits_compact_mxfile() {
        let mut doc = Diagram::new();
        let mut p = Page::new(1, "Tab 1");
        let mut s = Shape::new_rect(1, 1.0, 2.0, 2.0, 1.0);
        s.text = ShapeText::plain("Compressed <Hello> & World");
        p.add_shape(s);
        doc.pages = vec![p];
        let bytes = write_compressed(&doc).unwrap();
        let xml = std::str::from_utf8(&bytes).unwrap();
        assert!(xml.contains("compressed=\"true\""));
        assert!(xml.contains("name=\"Tab 1\""));
        assert!(!xml.contains("<mxGraphModel"));
    }

    #[cfg(feature = "read")]
    #[test]
    fn read_write_minimal_round_trip() {
        let mut doc = Diagram::new();
        let mut p = Page::new(1, "Tab 1");
        let mut s = Shape::new_rect(1, 1.0, 2.0, 2.0, 1.0);
        s.text = ShapeText::plain("Hello & <World>\nLine 2");
        p.add_shape(s);
        doc.pages = vec![p];
        let bytes = write(&doc, Vec::new()).unwrap();
        let (rt, loaded) = read(&bytes).unwrap();
        assert_eq!(loaded.pages, 1);
        assert_eq!(loaded.shapes, 1);
        assert_eq!(rt.pages[0].shapes[0].text.plain_string(), "Hello & <World>\nLine 2");

        let cbytes = write_compressed(&doc).unwrap();
        let (crt, cloaded) = read(&cbytes).unwrap();
        assert_eq!(cloaded.pages, 1);
        assert_eq!(cloaded.shapes, 1);
        assert_eq!(crt.pages[0].shapes[0].text.plain_string(), "Hello & <World>\nLine 2");
    }
}
