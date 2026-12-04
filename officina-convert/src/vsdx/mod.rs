//! `[MS-VSDX]` Visio OPC packages (`.vsdx`, `.vssx`, `.vstx`, `.vsdm`, `.vssm`, `.vstm`)
//! in and out (docs/spec/officina-diagram.md §4.3, §5.1–§5.3, §9 D3).
//!
//! `read` compiles only under `feature = "read"` (inside the sandboxed
//! `officina-convert` worker). `write` compiles unconditionally with zero XML
//! or image parsers so `atrium-diagram` can link `officina-convert` with
//! `default-features = false`.

#[cfg(feature = "read")]
pub mod read;
pub mod write;

#[cfg(feature = "read")]
pub use read::{read, read_stencil, Loaded, VsdxError};
pub use write::{write, write_kind, write_stencil, write_stencil_kind};

/// Visio 2013+ main XML namespace (`[MS-VSDX]`).
pub const NS_VISIO_2012: &str = "http://schemas.microsoft.com/office/visio/2012/main";
/// Baseline `[MS-VSDX]` 2011 core XML namespace.
pub const NS_VISIO_2011: &str = "http://schemas.microsoft.com/office/visio/2011/1/core";
/// OOXML relationships attribute namespace (`xmlns:r`).
pub const NS_REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
/// OPC package relationships namespace.
pub const NS_PKG_REL: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
/// OPC content types namespace.
pub const NS_CT: &str = "http://schemas.openxmlformats.org/package/2006/content-types";
/// DrawingML namespace (theme part).
pub const NS_DRAWINGML: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";

pub const REL_DOCUMENT: &str = "http://schemas.microsoft.com/visio/2010/relationships/document";
pub const REL_PAGES: &str = "http://schemas.microsoft.com/visio/2010/relationships/pages";
pub const REL_PAGE: &str = "http://schemas.microsoft.com/visio/2010/relationships/page";
pub const REL_MASTERS: &str = "http://schemas.microsoft.com/visio/2010/relationships/masters";
pub const REL_MASTER: &str = "http://schemas.microsoft.com/visio/2010/relationships/master";
pub const REL_WINDOWS: &str = "http://schemas.microsoft.com/visio/2010/relationships/windows";
pub const REL_COMMENTS: &str = "http://schemas.microsoft.com/visio/2010/relationships/comments";
pub const REL_CONNECTIONS: &str = "http://schemas.microsoft.com/visio/2010/relationships/connections";
pub const REL_RECORDSETS: &str = "http://schemas.microsoft.com/visio/2010/relationships/recordsets";
pub const REL_THEME: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme";
pub const REL_IMAGE: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/image";
pub const REL_CORE_PROPS: &str = "http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties";
pub const REL_VBA: &str = "http://schemas.microsoft.com/office/2006/relationships/vbaProject";

pub const CT_DRAWING: &str = "application/vnd.ms-visio.drawing.main+xml";
pub const CT_STENCIL: &str = "application/vnd.ms-visio.stencil.main+xml";
pub const CT_TEMPLATE: &str = "application/vnd.ms-visio.template.main+xml";
pub const CT_DRAWING_MACRO: &str = "application/vnd.ms-visio.drawing.macroEnabled.main+xml";
pub const CT_STENCIL_MACRO: &str = "application/vnd.ms-visio.stencil.macroEnabled.main+xml";
pub const CT_TEMPLATE_MACRO: &str = "application/vnd.ms-visio.template.macroEnabled.main+xml";
pub const CT_PAGES: &str = "application/vnd.ms-visio.pages+xml";
pub const CT_PAGE: &str = "application/vnd.ms-visio.page+xml";
pub const CT_MASTERS: &str = "application/vnd.ms-visio.masters+xml";
pub const CT_MASTER: &str = "application/vnd.ms-visio.master+xml";
pub const CT_WINDOWS: &str = "application/vnd.ms-visio.windows+xml";
pub const CT_COMMENTS: &str = "application/vnd.ms-visio.comments+xml";
pub const CT_THEME: &str = "application/vnd.openxmlformats-officedocument.theme+xml";
pub const CT_CORE_PROPS: &str = "application/vnd.openxmlformats-package.core-properties+xml";
pub const CT_VBA: &str = "application/vnd.ms-office.vbaProject";

/// ShapeSheet `User.*` cell preserving Atrium's structured `DataGraphic` rules across `.vsdx` round-trips.
pub const CELL_ATRIUM_DATA_GRAPHIC: &str = "User.AtriumDataGraphic";
/// Row name inside `<Section N="User">` for structured `DataGraphic` rules.
pub(crate) const USER_ATRIUM_DATA_GRAPHIC: &str = "AtriumDataGraphic";

/// Visio OPC package variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VsdxKind {
    Vsdx,
    Vssx,
    Vstx,
    Vsdm,
    Vssm,
    Vstm,
}

impl VsdxKind {
    pub const fn main_content_type(self) -> &'static str {
        match self {
            Self::Vsdx => CT_DRAWING,
            Self::Vssx => CT_STENCIL,
            Self::Vstx => CT_TEMPLATE,
            Self::Vsdm => CT_DRAWING_MACRO,
            Self::Vssm => CT_STENCIL_MACRO,
            Self::Vstm => CT_TEMPLATE_MACRO,
        }
    }

    pub const fn is_macro_enabled(self) -> bool {
        matches!(self, Self::Vsdm | Self::Vssm | Self::Vstm)
    }

    pub const fn is_stencil(self) -> bool {
        matches!(self, Self::Vssx | Self::Vssm)
    }

    pub fn from_content_type(ct: &str) -> Self {
        let lower = ct.to_ascii_lowercase();
        if lower.contains("stencil.macroenabled") {
            Self::Vssm
        } else if lower.contains("stencil") {
            Self::Vssx
        } else if lower.contains("template.macroenabled") {
            Self::Vstm
        } else if lower.contains("template") {
            Self::Vstx
        } else if lower.contains("macroenabled") {
            Self::Vsdm
        } else {
            Self::Vsdx
        }
    }
}

/// Returns `true` if `path` or `content_type` belongs to an inert VBA project or signature.
pub(crate) fn is_vba_part(path: &str, content_type: &str) -> bool {
    let p = path.to_ascii_lowercase();
    let ct = content_type.to_ascii_lowercase();
    p.ends_with("vbaproject.bin")
        || p.contains("vbaprojectsignature")
        || p.ends_with("vbaproject.bin.rels")
        || ct.contains("vbaproject")
}

/// Canonical bullet characters supported across `.vsdx`, `.vdx`, and `.odg`.
pub(crate) const BULLET_CHARS: [char; 8] = [
    '\u{2022}', // • (Visio Bullet=1, ODF default)
    '\u{25E6}', // ◦ (Visio Bullet=2)
    '\u{25AA}', // ▪ (Visio Bullet=3)
    '\u{25AB}', // ▫ (Visio Bullet=4)
    '\u{25C6}', // ◆ (Visio Bullet=5)
    '\u{27A2}', // ➢ (Visio Bullet=6)
    '\u{2713}', // ✓ (Visio Bullet=7)
    '\u{2023}', // ‣ (triangular bullet)
];

/// Maps a Visio `<Section N="Paragraph">` `Bullet` code and optional `BulletStr`
/// to a non-empty bullet marker string (`None` when `code == 0` and `custom` is empty).
pub(crate) fn visio_bullet_str(code: u32, custom: Option<&str>) -> Option<String> {
    if let Some(ch) = custom
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.chars().next())
        .filter(|c| !c.is_control() && !c.is_whitespace())
    {
        return Some(ch.to_string());
    }
    if code == 0 {
        return None;
    }
    let ch = match code {
        1 => '\u{2022}',
        2 => '\u{25E6}',
        3 => '\u{25AA}',
        4 => '\u{25AB}',
        5 => '\u{25C6}',
        6 => '\u{27A2}',
        7 => '\u{2713}',
        _ => '\u{2022}',
    };
    Some(ch.to_string())
}

/// Maps a bullet glyph back to its Visio `Bullet` numeric code (`1..=7`).
pub(crate) fn bullet_char_to_visio_code(ch: char) -> u32 {
    match ch {
        '\u{2022}' => 1,
        '\u{25E6}' => 2,
        '\u{25AA}' => 3,
        '\u{25AB}' => 4,
        '\u{25C6}' => 5,
        '\u{27A2}' => 6,
        '\u{2713}' => 7,
        _ => 1,
    }
}

/// Strips a leading bullet marker (`"• "`, `"◦ "`, etc.) from a paragraph's first span.
pub(crate) fn strip_bullet_prefix(s: &str) -> Option<(char, &str)> {
    let mut chars = s.chars();
    let first = chars.next()?;
    if !BULLET_CHARS.contains(&first) {
        return None;
    }
    let rest = chars.as_str();
    if let Some(after) = rest.strip_prefix(' ').or_else(|| rest.strip_prefix('\t')) {
        Some((first, after))
    } else if rest.is_empty() {
        Some((first, ""))
    } else {
        None
    }
}

/// Returns `true` when `s` already starts with a recognized bullet marker or `bullet`.
pub(crate) fn starts_with_bullet(s: &str, bullet: &str) -> bool {
    if strip_bullet_prefix(s).is_some() {
        return true;
    }
    if !bullet.is_empty() {
        if let Some(rest) = s.strip_prefix(bullet) {
            if rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') {
                return true;
            }
        }
    }
    false
}
