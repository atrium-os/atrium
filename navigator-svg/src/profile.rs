//! The strict SVG profile: what any SVG must be before anything renders it
//! (threat model §2.4). Moved here from navigator-backend's `svg.rs` so the
//! bitmap path and the vector path check the same thing.
//!
//! The limits are set from the corpora's 279 distinct SVGs (2026-11-06):
//! bytes p50 2.4 kB, max 438 kB; elements max 288; depth max 9; path
//! segments max 15,000; no script, foreignObject, filter or external
//! reference in any of them. See the backend's `svg.rs` for the full list
//! of what is refused by name and why.

pub const MAX_SVG_BYTES: usize = 1 << 20;
pub const MAX_ELEMENTS: usize = 10_000;
pub const MAX_DEPTH: usize = 64;
pub const MAX_PATH_SEGMENTS: usize = 200_000;
pub const MAX_STOPS: usize = 1_024;
pub const MAX_EXPANDED_NODES: u64 = 20_000;
pub const MAX_LAYER_DEPTH: usize = 8;
/// Expanded nodes × output pixels: a cap on the rasteriser's work, so a
/// thousand full-canvas shapes at 16k² is refused before it runs.
pub const MAX_WORK: u64 = 1 << 31;

const SVG_NS: &str = "http://www.w3.org/2000/svg";

/// SVG-namespace elements the profile draws.
const ALLOWED: &[&str] = &["svg", "g", "defs", "symbol", "use", "path", "rect", "circle", "ellipse", "line",
    "polyline", "polygon", "linearGradient", "radialGradient", "stop", "clipPath", "mask", "pattern",
    "title", "desc", "metadata", "style", "a", "switch", "view"];

/// Refused by name, with the reason the measurement counts.
fn refused_element(name: &str) -> Option<&'static str> {
    Some(match name {
        "script" => "script",
        "foreignObject" => "foreignObject",
        "image" | "feImage" => "embedded image",
        "text" | "tspan" | "textPath" | "tref" | "font" | "font-face" | "glyph" | "altGlyph" => "text (v1)",
        "filter" => "filter",
        n if n.starts_with("fe") => "filter",
        "animate" | "animateMotion" | "animateTransform" | "animateColor" | "set" | "mpath" | "discard" => "animation",
        "marker" => "marker",
        "iframe" | "video" | "audio" | "canvas" | "object" | "embed" => "embedded content",
        "cursor" => "cursor",
        _ => return None,
    })
}

/// What passed the profile: the tree's figures, for the work check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checked { pub elements: usize, pub expanded: u64, pub layer_depth: usize, pub segments: usize }

fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    if nb.is_empty() {
        return Some(0);
    }
    if hb.len() < nb.len() {
        return None;
    }
    let mut i = 0;
    while i + nb.len() <= hb.len() {
        let mut j = 0;
        let mut eq = true;
        while j < nb.len() {
            if !hb[i + j].eq_ignore_ascii_case(&nb[j]) {
                eq = false;
                break;
            }
            j += 1;
        }
        if eq {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    find_ascii_ci(haystack, needle).is_some()
}

/// The text with any bare DOCTYPEs removed, or a refusal for an internal subset
/// or an entity.
pub fn without_doctype(text: &str) -> Result<std::borrow::Cow<'_, str>, &'static str> {
    if contains_ascii_ci(text, "<!ENTITY") {
        return Err("DTD entity");
    }
    let mut rest = text;
    let mut out: Option<String> = None;
    while let Some(at) = find_ascii_ci(rest, "<!DOCTYPE") {
        let after = &rest[at..];
        let end = after.find('>').ok_or("unterminated DOCTYPE")?;
        if after[..end].contains('[') {
            return Err("DTD internal subset");
        }
        let s = out.get_or_insert_with(|| String::with_capacity(text.len()));
        s.push_str(&rest[..at]);
        rest = &after[end + 1..];
    }
    match out {
        Some(mut s) => {
            s.push_str(rest);
            Ok(s.into())
        }
        None => Ok(text.into()),
    }
}

fn local_refs_only(v: &str) -> bool {
    let mut rest = v;
    while let Some(i) = find_ascii_ci(rest, "url(") {
        let b = &rest.as_bytes()[i + 4..];
        let mut k = 0;
        while k < b.len() && matches!(b[k], b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'') {
            k += 1;
        }
        if k >= b.len() || b[k] != b'#' {
            return false;
        }
        rest = &rest[i + 4..];
    }
    true
}

/// Path segments: one per command letter (implicit repeats are bounded by
/// the bytes anyway, and usvg's own parser bounds them by length).
fn segments(d: &str) -> usize {
    d.bytes()
        .filter(|&b| {
            matches!(
                b,
                b'M' | b'L' | b'H' | b'V' | b'C' | b'S' | b'Q' | b'T' | b'A' | b'Z'
                    | b'm' | b'l' | b'h' | b'v' | b'c' | b's' | b'q' | b't' | b'a' | b'z'
            )
        })
        .count()
}

/// Check a parsed document against the profile.
pub fn check(doc: &roxmltree::Document) -> Result<Checked, &'static str> {
    let root = doc.root_element();
    if root.tag_name().name() != "svg" { return Err("root is not svg") }
    let mut ids: std::collections::HashMap<&str, roxmltree::Node> = Default::default();
    fn walk<'a, 'i>(n: roxmltree::Node<'a, 'i>, depth: usize, layer: usize, st: &mut (usize, usize, usize, usize),
                    ids: &mut std::collections::HashMap<&'a str, roxmltree::Node<'a, 'i>>) -> Result<(), &'static str> {
        if !n.is_element() { return Ok(()) }
        if depth > MAX_DEPTH { return Err("nested too deeply") }
        st.0 += 1;
        if st.0 > MAX_ELEMENTS { return Err("too many elements") }
        let name = n.tag_name().name();
        let in_svg = n.tag_name().namespace().is_none_or(|ns| ns == SVG_NS);
        if in_svg {
            if let Some(why) = refused_element(name) { return Err(why) }
            if !ALLOWED.contains(&name) { return Err("element not in the SVG profile") }
        }
        let mut layer = layer;
        for a in n.attributes() {
            let (an, v) = (a.name(), a.value());
            if an.starts_with("on") { return Err("event handler") }
            if an == "href" && !v.starts_with('#') { return Err("external reference") }
            if !local_refs_only(v) { return Err("external reference") }
            if an == "filter" && !v.trim().eq_ignore_ascii_case("none") { return Err("filter") }
            if an == "style" && (contains_ascii_ci(v, "@import") || (contains_ascii_ci(v, "filter:") && !contains_ascii_ci(v, "filter:none"))) { return Err("filter") }
            if an == "d" { st.1 += segments(v) }
            if an == "id" { ids.insert(v, n); }
        }
        if n.attribute("mask").is_some() || n.attribute("clip-path").is_some()
            || n.attribute("opacity").is_some_and(|o| o.trim() != "1") || name == "mask" || name == "pattern" {
            layer += 1;
            st.3 = st.3.max(layer);
            if layer > MAX_LAYER_DEPTH { return Err("layers nested too deeply") }
        }
        if st.1 > MAX_PATH_SEGMENTS { return Err("too many path segments") }
        if name == "stop" { st.2 += 1; if st.2 > MAX_STOPS { return Err("too many gradient stops") } }
        if name == "style" {
            let css: String = n.children().filter_map(|c| c.text()).collect();
            if contains_ascii_ci(&css, "@import") { return Err("external reference") }
            if contains_ascii_ci(&css, "@font-face") { return Err("text (v1)") }
            if !local_refs_only(&css) { return Err("external reference") }
            if contains_ascii_ci(&css, "filter") { return Err("filter") }
        }
        for c in n.children() { walk(c, depth + 1, layer, st, ids)? }
        Ok(())
    }
    let mut st = (0usize, 0usize, 0usize, 0usize);
    walk(root, 1, 0, &mut st, &mut ids)?;
    let (elements, segs, _stops, max_layer) = st;
    // ★ `<use>` expansion, the billion-laughs of SVG: a `use` of a group of
    // ten `use`s of a group of ten… Computed bottom-up with memoisation, so
    // the check itself is linear however large the expansion would be; a
    // reference cycle is refused.
    fn expanded<'a, 'i>(n: roxmltree::Node<'a, 'i>, ids: &std::collections::HashMap<&'a str, roxmltree::Node<'a, 'i>>,
                        memo: &mut std::collections::HashMap<roxmltree::NodeId, u64>,
                        busy: &mut std::collections::HashSet<roxmltree::NodeId>) -> Result<u64, &'static str> {
        if let Some(v) = memo.get(&n.id()) { return Ok(*v) }
        if !busy.insert(n.id()) { return Err("use cycle") }
        let mut total: u64 = 1;
        if n.tag_name().name() == "use" {
            if let Some(target) = n.attributes().find(|a| a.name() == "href").and_then(|a| a.value().strip_prefix('#')).and_then(|id| ids.get(id)) {
                total = total.saturating_add(expanded(*target, ids, memo, busy)?);
            }
        }
        for c in n.children().filter(|c| c.is_element()) {
            total = total.saturating_add(expanded(c, ids, memo, busy)?);
            if total > MAX_EXPANDED_NODES { break }
        }
        busy.remove(&n.id());
        memo.insert(n.id(), total);
        Ok(total)
    }
    let mut memo = Default::default();
    let mut busy = Default::default();
    let expanded = expanded(root, &ids, &mut memo, &mut busy)?;
    if expanded > MAX_EXPANDED_NODES { return Err("too many nodes after use expansion") }
    Ok(Checked { elements, expanded, layer_depth: max_layer, segments: segs })
}


/// Why an SVG was not loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadError {
    /// Outside the profile, by name.
    Refused(&'static str),
    /// Not well-formed XML, or usvg could not make a tree of it.
    Corrupt(String),
}

/// Parse `bytes` once (roxmltree, DTDs off; a bare DOCTYPE dropped), check
/// the profile on that tree, and hand the same tree to usvg with resolvers
/// that resolve nothing and no fonts. The tree and what the check counted.
pub fn load(bytes: &[u8]) -> Result<(usvg::Tree, Checked), LoadError> {
    if bytes.len() > MAX_SVG_BYTES { return Err(LoadError::Refused("over the SVG size limit")) }
    if bytes.starts_with(&[0x1f, 0x8b]) { return Err(LoadError::Refused("compressed (svgz)")) }
    let text = std::str::from_utf8(bytes).map_err(|_| LoadError::Refused("not UTF-8"))?;
    let text = without_doctype(text).map_err(LoadError::Refused)?;
    let opt = roxmltree::ParsingOptions { allow_dtd: false, nodes_limit: (MAX_ELEMENTS as u32) * 8, ..Default::default() };
    let doc = roxmltree::Document::parse_with_options(&text, opt).map_err(|e| LoadError::Corrupt(format!("XML: {e}")))?;
    let checked = check(&doc).map_err(LoadError::Refused)?;
    let options = usvg::Options {
        resources_dir: None,
        image_href_resolver: usvg::ImageHrefResolver { resolve_data: Box::new(|_, _, _| None), resolve_string: Box::new(|_, _| None) },
        default_size: usvg::Size::from_wh(300.0, 150.0).expect("size"),
        ..usvg::Options::default()
    };
    let tree = usvg::Tree::from_xmltree(&doc, &options).map_err(|e| LoadError::Corrupt(format!("{e}")))?;
    Ok((tree, checked))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_case_and_multiple_doctypes_and_urls_are_handled() {
        // Case-insensitive and repeated bare DOCTYPEs are stripped; internal subsets fail.
        let cleaned = without_doctype("<!DoCtYpE svg><!doctype svg><svg xmlns='http://www.w3.org/2000/svg'/>").unwrap();
        assert_eq!(cleaned, "<svg xmlns='http://www.w3.org/2000/svg'/>");
        assert_eq!(without_doctype("<!dOcTyPe svg [<!ELEMENT x ANY>]>"), Err("DTD internal subset"));
        assert_eq!(without_doctype("<!entity x 'y'>"), Err("DTD entity"));

        // Case-insensitive CSS url(...) external reference rejection.
        assert!(local_refs_only("fill: URL(#grad); stroke: Url('#s')"));
        assert!(!local_refs_only("fill: URL(https://evil.example/a)"));
        assert!(!local_refs_only("background: Url(//evil.example/a)"));

        // Case-insensitive CSS @import / filter: checks inside attributes and <style>.
        let svg_import = b"<svg xmlns='http://www.w3.org/2000/svg'><style>@IMPORT url(#a);</style></svg>";
        assert_eq!(load(svg_import).unwrap_err(), LoadError::Refused("external reference"));
        let svg_filter = b"<svg xmlns='http://www.w3.org/2000/svg'><rect style='FILTER: blur(2px)'/></svg>";
        assert_eq!(load(svg_filter).unwrap_err(), LoadError::Refused("filter"));

        // Self-referential <use> cycle is refused.
        let svg_cycle = b"<svg xmlns='http://www.w3.org/2000/svg'><g id='a'><use href='#a'/></g></svg>";
        assert_eq!(load(svg_cycle).unwrap_err(), LoadError::Refused("use cycle"));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_local_refs_and_ci_search_no_panic() {
        let len: usize = kani::any();
        kani::assume(len <= 6);
        let buf: [u8; 6] = kani::any();
        for i in 0..6 {
            kani::assume(buf[i] <= 0x7f);
        }
        // SAFETY: every byte in buf[..len] is <= 0x7f (valid ASCII UTF-8).
        let s = unsafe { std::str::from_utf8_unchecked(&buf[..len]) };
        let _ = local_refs_only(s);
        let _ = find_ascii_ci(s, "url(");
        assert!(segments(s) <= len);
    }
}
