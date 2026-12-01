//! Shared Open Packaging Conventions (ISO/IEC 29500-2) helpers for `.docx`,
//! `.xlsx`, `.pptx`, and `.vsdx` (docs/spec/officina-diagram.md §4.3).
//!
//! Path normalization and validation (`rels_path`, `resolve_target`, `path_ok`)
//! have zero XML dependencies so writers can use them when `officina-convert`
//! is linked with `default-features = false`. Streaming `.rels` and
//! `[Content_Types].xml` readers live behind `#[cfg(feature = "read")]`.

use std::collections::HashMap;
use std::fmt;

#[cfg(feature = "read")]
use quick_xml::events::{BytesStart, Event};
#[cfg(feature = "read")]
use quick_xml::Reader;

#[cfg(feature = "read")]
use crate::zip::{Archive, ZipError};

/// Maximum uncompressed byte size of a single `.rels` or `[Content_Types].xml` part.
pub const MAX_OPC_XML_BYTES: u64 = 16 << 20;
/// Maximum number of `<Relationship>` entries accepted from one `.rels` part.
pub const MAX_RELS: usize = 65_536;
/// Maximum number of `<Override>` + `<Default>` entries accepted from `[Content_Types].xml`.
pub const MAX_CONTENT_TYPES: usize = 65_536;
/// Maximum length of a normalized internal OPC part path.
pub const MAX_PART_PATH: usize = 1024;

#[cfg(feature = "read")]
#[derive(Debug)]
pub enum OpcError {
    Zip(ZipError),
    Xml(String),
    Bad(String),
}

#[cfg(feature = "read")]
impl fmt::Display for OpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpcError::Zip(e) => write!(f, "{e}"),
            OpcError::Xml(e) => write!(f, "{e}"),
            OpcError::Bad(e) => write!(f, "{e}"),
        }
    }
}

#[cfg(feature = "read")]
impl std::error::Error for OpcError {}

#[cfg(feature = "read")]
impl From<ZipError> for OpcError {
    fn from(e: ZipError) -> Self {
        OpcError::Zip(e)
    }
}

/// One parsed `<Relationship>` from a `.rels` part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rel {
    pub id: String,
    pub kind: String,
    pub target: String,
    pub external: bool,
}

impl Rel {
    /// The last `/`-separated segment of `kind` (e.g. `"officeDocument"`, `"slide"`).
    pub fn short_kind(&self) -> &str {
        self.kind.rsplit('/').next().unwrap_or("")
    }
}

/// Parsed `[Content_Types].xml`: part-path overrides and extension defaults.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ContentTypes {
    /// Lowercase normalized part name (no leading `/`) → media type.
    pub overrides: HashMap<String, String>,
    /// Lowercase file extension (no leading `.`) → media type.
    pub defaults: HashMap<String, String>,
}

impl ContentTypes {
    /// Resolves the media type of `part` (checking `<Override>` first, then `<Default>`).
    pub fn media_type(&self, part: &str) -> Option<&str> {
        let norm = part.trim_start_matches('/').to_ascii_lowercase();
        if let Some(t) = self.overrides.get(&norm) {
            return Some(t.as_str());
        }
        let (_, ext) = norm.rsplit_once('.')?;
        if ext.is_empty() || ext.contains('/') {
            return None;
        }
        self.defaults.get(ext).map(String::as_str)
    }
}

/// Returns the `.rels` path associated with `part` (`""` → `"_rels/.rels"`).
pub fn rels_path(part: &str) -> String {
    let (dir, file) = part.rsplit_once('/').unwrap_or(("", part));
    if dir.is_empty() {
        format!("_rels/{file}.rels")
    } else {
        format!("{dir}/_rels/{file}.rels")
    }
}

/// Resolves an internal OPC `target` relative to `part` (e.g. `xl/workbook.xml` +
/// `worksheets/sheet1.xml` → `xl/worksheets/sheet1.xml`), normalizing `.` and `..`
/// and stripping any leading `/`.
pub fn resolve_target(part: &str, target: &str) -> String {
    let mut parts: Vec<&str> = if target.starts_with('/') {
        Vec::new()
    } else {
        let dir = part.rsplit_once('/').map_or("", |(d, _)| d);
        dir.split('/').filter(|s| !s.is_empty()).collect()
    };
    for seg in target.split('/') {
        match seg {
            ".." => {
                parts.pop();
            }
            "." | "" => {}
            s => parts.push(s),
        }
    }
    parts.join("/")
}

/// Validates a normalized internal OPC part path: non-empty, bounded length,
/// no leading `/`, no `\` or control characters, and no empty, `.`, or `..` segments.
pub fn path_ok(path: &str) -> bool {
    if path.is_empty() || path.len() > MAX_PART_PATH || path.starts_with('/') || path.ends_with('/') {
        return false;
    }
    if path.chars().any(|c| c.is_control() || c == '\\') {
        return false;
    }
    path.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

#[cfg(feature = "read")]
fn read_bounded(z: &Archive, name: &str, max_bytes: u64) -> Result<Option<Vec<u8>>, OpcError> {
    let Some(entry) = z.find(name) else {
        return Ok(None);
    };
    if entry.size > max_bytes {
        return Err(OpcError::Bad(format!("{name} exceeds {} MiB limit", max_bytes >> 20)));
    }
    z.read(entry).map(Some).map_err(OpcError::Zip)
}

#[cfg(feature = "read")]
fn attr_val(e: &BytesStart<'_>, key: &[u8], part: &str) -> Result<Option<String>, OpcError> {
    for a in e.attributes() {
        let a = a.map_err(|err| OpcError::Xml(format!("{part}: {err}")))?;
        if a.key.as_ref() == key {
            return a
                .unescape_value()
                .map(|v| Some(v.into_owned()))
                .map_err(|err| OpcError::Xml(format!("{part}: {err}")));
        }
    }
    Ok(None)
}

/// Reads and resolves all `<Relationship>` elements for `part` (`""` for package root).
/// Missing `.rels` parts return an empty `Vec`. Rejects DTDs and enforces
/// `MAX_OPC_XML_BYTES` and `MAX_RELS`.
#[cfg(feature = "read")]
pub fn read_rels(z: &Archive, part: &str) -> Result<Vec<Rel>, OpcError> {
    let path = rels_path(part);
    let Some(data) = read_bounded(z, &path, MAX_OPC_XML_BYTES)? else {
        return Ok(Vec::new());
    };
    let mut r = Reader::from_reader(data.as_slice());
    r.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut out = Vec::new();
    loop {
        match r.read_event_into(&mut buf) {
            Ok(Event::DocType(_)) => return Err(OpcError::Xml(format!("{path}: DTDs are not permitted"))),
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) if e.local_name().as_ref() == b"Relationship" => {
                if out.len() >= MAX_RELS {
                    return Err(OpcError::Bad(format!("{path}: exceeds {MAX_RELS} relationships")));
                }
                let (Some(id), Some(raw_target)) = (attr_val(&e, b"Id", &path)?, attr_val(&e, b"Target", &path)?) else {
                    buf.clear();
                    continue;
                };
                let kind = attr_val(&e, b"Type", &path)?.unwrap_or_default();
                let external = attr_val(&e, b"TargetMode", &path)?.is_some_and(|m| m.eq_ignore_ascii_case("External"));
                let target = if external { raw_target } else { resolve_target(part, &raw_target) };
                out.push(Rel { id, kind, target, external });
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => return Err(OpcError::Xml(format!("{path}: {err}"))),
        }
        buf.clear();
    }
    Ok(out)
}

/// Reads `[Content_Types].xml` from `z`. Missing `[Content_Types].xml` returns
/// an empty [`ContentTypes`]. Rejects DTDs and enforces `MAX_OPC_XML_BYTES` and
/// `MAX_CONTENT_TYPES`.
#[cfg(feature = "read")]
pub fn read_content_types(z: &Archive) -> Result<ContentTypes, OpcError> {
    const NAME: &str = "[Content_Types].xml";
    let Some(data) = read_bounded(z, NAME, MAX_OPC_XML_BYTES)? else {
        return Ok(ContentTypes::default());
    };
    let mut r = Reader::from_reader(data.as_slice());
    r.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut out = ContentTypes::default();
    let mut count = 0usize;
    loop {
        match r.read_event_into(&mut buf) {
            Ok(Event::DocType(_)) => return Err(OpcError::Xml(format!("{NAME}: DTDs are not permitted"))),
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => match e.local_name().as_ref() {
                b"Override" => {
                    if count >= MAX_CONTENT_TYPES {
                        return Err(OpcError::Bad(format!("{NAME}: exceeds {MAX_CONTENT_TYPES} entries")));
                    }
                    if let (Some(p), Some(t)) = (attr_val(&e, b"PartName", NAME)?, attr_val(&e, b"ContentType", NAME)?) {
                        out.overrides.insert(p.trim_start_matches('/').to_ascii_lowercase(), t);
                        count += 1;
                    }
                }
                b"Default" => {
                    if count >= MAX_CONTENT_TYPES {
                        return Err(OpcError::Bad(format!("{NAME}: exceeds {MAX_CONTENT_TYPES} entries")));
                    }
                    if let (Some(x), Some(t)) = (attr_val(&e, b"Extension", NAME)?, attr_val(&e, b"ContentType", NAME)?) {
                        out.defaults.insert(x.trim_start_matches('.').to_ascii_lowercase(), t);
                        count += 1;
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => return Err(OpcError::Xml(format!("{NAME}: {err}"))),
        }
        buf.clear();
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_resolution_and_validation() {
        assert_eq!(rels_path(""), "_rels/.rels");
        assert_eq!(rels_path("visio/document.xml"), "visio/_rels/document.xml.rels");
        assert_eq!(rels_path("visio/pages/page1.xml"), "visio/pages/_rels/page1.xml.rels");

        assert_eq!(resolve_target("visio/pages/pages.xml", "page1.xml"), "visio/pages/page1.xml");
        assert_eq!(resolve_target("visio/pages/page1.xml", "../media/image1.png"), "visio/media/image1.png");
        assert_eq!(resolve_target("visio/pages/page1.xml", "/visio/masters/master1.xml"), "visio/masters/master1.xml");
        assert_eq!(resolve_target("visio/pages/page1.xml", "/visio/../visio/./document.xml"), "visio/document.xml");

        assert!(path_ok("visio/document.xml"));
        assert!(path_ok("visio/vbaProject.bin"));
        assert!(!path_ok(""));
        assert!(!path_ok("/visio/document.xml"));
        assert!(!path_ok("visio/"));
        assert!(!path_ok("visio/../secret"));
        assert!(!path_ok("visio/./document.xml"));
        assert!(!path_ok("visio//document.xml"));
        assert!(!path_ok("visio\\document.xml"));
        assert!(!path_ok("visio/doc\0.xml"));
    }

    #[cfg(feature = "read")]
    #[test]
    fn reads_rels_and_content_types_and_rejects_dtds() {
        use crate::zip::ZipWriter;

        let mut zw = ZipWriter::new(Vec::new());
        zw.add(
            "[Content_Types].xml",
            br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="png" ContentType="image/png"/>
  <Override PartName="/visio/document.xml" ContentType="application/vnd.ms-visio.drawing.main+xml"/>
</Types>"#,
        )
        .unwrap();
        zw.add(
            "visio/pages/_rels/page1.xml.rels",
            br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/a&amp;b.png"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://example.org/?a=1&amp;b=2" TargetMode="External"/>
</Relationships>"#,
        )
        .unwrap();
        let bytes = zw.finish().unwrap();
        let z = Archive::open(&bytes).unwrap();

        let ct = read_content_types(&z).unwrap();
        assert_eq!(ct.media_type("visio/document.xml"), Some("application/vnd.ms-visio.drawing.main+xml"));
        assert_eq!(ct.media_type("/VISIO/DOCUMENT.XML"), Some("application/vnd.ms-visio.drawing.main+xml"));
        assert_eq!(ct.media_type("visio/media/logo.PNG"), Some("image/png"));
        assert_eq!(ct.media_type("visio/unknown"), None);
        assert_eq!(ct.media_type("png"), None);
        assert_eq!(ct.media_type("dir.png/file"), None);
        assert_eq!(ct.media_type("file."), None);

        let rels = read_rels(&z, "visio/pages/page1.xml").unwrap();
        assert_eq!(rels.len(), 2);
        assert_eq!(rels[0].id, "rId1");
        assert_eq!(rels[0].short_kind(), "image");
        assert_eq!(rels[0].target, "visio/media/a&b.png");
        assert!(!rels[0].external);
        assert_eq!(rels[1].id, "rId2");
        assert_eq!(rels[1].target, "https://example.org/?a=1&b=2");
        assert!(rels[1].external);
        assert!(read_rels(&z, "visio/missing.xml").unwrap().is_empty());

        // DTDs are rejected in both .rels and [Content_Types].xml.
        let mut bad = ZipWriter::new(Vec::new());
        bad.add("_rels/.rels", b"<!DOCTYPE x><Relationships/>").unwrap();
        bad.add("[Content_Types].xml", b"<!DOCTYPE x><Types/>").unwrap();
        let bad_bytes = bad.finish().unwrap();
        let bad_z = Archive::open(&bad_bytes).unwrap();
        assert!(matches!(read_rels(&bad_z, ""), Err(OpcError::Xml(_))));
        assert!(matches!(read_content_types(&bad_z), Err(OpcError::Xml(_))));
    }
}
