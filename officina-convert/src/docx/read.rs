//! `.docx` in (ECMA-376 WordprocessingML, transitional), for the converter
//! process.
//!
//! Read: paragraphs with their styles and direct properties (alignment, indents,
//! spacing, line spacing, keeps, page breaks, widow control, outline level),
//! runs (bold, italic, underline, strike, size, colour, highlight and shading,
//! font, superscript and subscript, hyperlinks), footnotes and endnotes
//! (footnotes.xml and endnotes.xml), comments with their replies and resolved
//! state (comments.xml, commentsExtended.xml), tabs and line breaks, lists (numbering.xml: bullet or
//! numbered, level), tables (rows of cells of paragraphs, widths from the grid),
//! inline pictures (their bytes and frame), paragraph and character styles with
//! inheritance and the document defaults, page size and margins, and a header and
//! footer (page number fields become `{page}` and `{pages}`). Tracked changes
//! (`w:ins`, `w:del`, moves, `w:rPrChange`, inserted and deleted paragraph
//! marks, `w:trackRevisions`): one revision per author; deleted text is read
//! inline and made tombstones afterwards.
//!
//! Reported, not carried: floating pictures (kept in line), tables nested more
//! than one deep (their text kept), notes inside notes or headers, comments without a
//! range, tracked changes in notes and headers (insertions kept, deletions
//! dropped), deleted table rows, paragraph property changes (kept as made), fields other than
//! page numbers (their shown result kept), text boxes, charts, equations, embedded
//! objects. Kept inert: macros (`.docm`, not read).

use std::collections::HashMap;
use std::sync::Arc;

use officina_text::docprops::{clean_alt, clean_prop, merge_field_name_ok, EditRestriction, PasswordVerifier, RestrictionMode};
use officina_text::fields;
use officina_text::paginate::{COLUMN_BREAK, PAGE_BREAK};
use officina_text::model::{BibSource, BibStyle, IndexEntry, ParaFmtChange, SourceId, SourceKind, MAX_BIB_SOURCES, NoteNumFormat, NoteOptions, NoteRestart, NoteSeparator, NoteSettings, Bookmark, is_user_bookmark, MAX_BOOKMARKS, CaptionKind, CellBorders, CellPad, RowLook, VAlign, TableBorders, TableLook, TableStyle, HAlign as TableAlign, LOOK_HEADER, LOOK_TOTAL, LOOK_FIRST_COLUMN, LOOK_LAST_COLUMN, LOOK_BANDED_ROWS, LOOK_BANDED_COLUMNS, MAX_TABLE_STYLES, MAX_CELL_PAD, Border, BorderStyle, ParaBorders, DropCap, DROP_CAP_LINES, ListDef, ListLevel, NumFormat, LineNumbering, LineRestart, MAX_LIST_START, Caps, MAX_SPACING, SCALE_RANGE, EFFECT_OUTLINE, EFFECT_SHADOW, EFFECT_EMBOSS, EFFECT_ENGRAVE, Float, HAlign, Rel, Wrap, DEFAULT_FLOAT_GAP, MAX_FLOAT_OFFSET, Section, SectionStart, MAX_COLUMNS, BlockId, Field, Leader, TabAlign, TabStop, MAX_TABS, FmtChange, RevId, Revision, Align, Block, CellRef, CharAttrs, Comment, CommentId, MAX_COMMENTS, MAX_COMMENT_TEXT, HeaderFooter, Margins, ImageData, LineSpacing, ListKind, ListRef, Note, NoteId, NoteKind, ObjectRef, PageSetup, ParaProps, Style, StyleId, StyleKind, TextDoc, VertAlign, MAX_LIST_LEVEL, MAX_NOTES, MAX_NOTE_PARAS, MAX_MARGIN_PARAS, MAX_OBJECT_TWIPS, MAX_STYLES, OBJECT_CHAR};

use crate::report::{Kind, Report};
use crate::xml::{self, El};
use crate::zip::Archive;

#[derive(Debug)]
pub enum DocxError {
    Zip(crate::zip::ZipError),
    Xml(String),
    Bad(String),
}

impl std::fmt::Display for DocxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DocxError::Zip(e) => write!(f, "{e}"),
            DocxError::Xml(e) => write!(f, "damaged document XML: {e}"),
            DocxError::Bad(e) => write!(f, "not a document this can read: {e}"),
        }
    }
}

impl std::error::Error for DocxError {}

impl From<crate::zip::ZipError> for DocxError {
    fn from(e: crate::zip::ZipError) -> Self {
        DocxError::Zip(e)
    }
}

/// What reading found besides the document.
#[derive(Debug, Default)]
pub struct Loaded {
    pub report: Report,
    pub paragraphs: u64,
    pub pictures: u64,
}

/// Most bytes one picture may have.
pub const MAX_PICTURE: usize = 48 << 20;
/// Most pictures a document may carry.
pub const MAX_PICTURES: usize = 1 << 16;

fn part(a: &Archive, name: &str) -> Result<Option<El>, DocxError> {
    match a.read_name(name)? {
        Some(b) => xml::parse(&b).map(Some).map_err(|e| DocxError::Xml(format!("{name}: {e}"))),
        None => Ok(None),
    }
}

/// A part's relationships: id → (type's last segment, target, external).
fn rels(a: &Archive, part: &str) -> Result<HashMap<String, (String, String, bool)>, DocxError> {
    let (dir, file) = part.rsplit_once('/').unwrap_or(("", part));
    let name = if dir.is_empty() { format!("_rels/{file}.rels") } else { format!("{dir}/_rels/{file}.rels") };
    let mut out = HashMap::new();
    if let Some(r) = self::part(a, &name)? {
        for e in r.children("Relationship") {
            let (Some(id), Some(t), Some(target)) = (e.attr("Id"), e.attr("Type"), e.attr("Target")) else { continue };
            let kind = t.rsplit('/').next().unwrap_or("").to_string();
            let external = e.attr("TargetMode") == Some("External");
            let target = if external || target.starts_with('/') { target.trim_start_matches('/').to_string() } else { resolve(dir, target) };
            out.insert(id.to_string(), (kind, target, external));
        }
    }
    Ok(out)
}

/// `target` relative to `dir`, with `..` resolved.
fn resolve(dir: &str, target: &str) -> String {
    let mut parts: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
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

fn val(e: &El) -> Option<&str> {
    e.attr("w:val")
}
/// An on/off property: present and not "0"/"false"/"off".
fn on(e: &El) -> bool {
    !matches!(val(e), Some("0" | "false" | "off" | "none"))
}
fn num(s: Option<&str>) -> Option<i64> {
    s.and_then(|v| v.trim().parse::<f64>().ok()).filter(|v| v.is_finite()).map(|v| v as i64)
}
fn twips(s: Option<&str>) -> Option<i32> {
    num(s).map(|v| v.clamp(-31680, 31680) as i32)
}
fn color(s: Option<&str>) -> Option<u32> {
    let s = s?;
    if s.len() != 6 {
        return None;
    }
    u32::from_str_radix(s, 16).ok()
}

/// Word's highlight colour names.
fn highlight(name: &str) -> Option<u32> {
    Some(match name {
        "yellow" => 0xFFFF00,
        "green" => 0x00FF00,
        "cyan" => 0x00FFFF,
        "magenta" => 0xFF00FF,
        "blue" => 0x0000FF,
        "red" => 0xFF0000,
        "darkBlue" => 0x000080,
        "darkCyan" => 0x008080,
        "darkGreen" => 0x008000,
        "darkMagenta" => 0x800080,
        "darkRed" => 0x800000,
        "darkYellow" => 0x808000,
        "darkGray" => 0x808080,
        "lightGray" => 0xC0C0C0,
        "black" => 0x000000,
        "white" => 0xFFFFFF,
        _ => return None,
    })
}

/// A BCP 47 tag as Officina keeps one, or `None` for anything else.
pub(crate) fn lang_tag(s: &str) -> Option<Arc<str>> {
    let s = s.trim();
    (!s.is_empty() && s.len() <= 35 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')).then(|| Arc::from(s))
}

/// Character properties (`w:rPr`).
fn rpr(e: &El, rep: &mut Report) -> CharAttrs {
    let mut a = CharAttrs::default();
    for p in e.els() {
        match p.name.as_str() {
            "w:b" => a.bold = Some(on(p)),
            "w:i" => a.italic = Some(on(p)),
            "w:u" => a.underline = Some(on(p)),
            "w:strike" => a.strike = Some(on(p)),
            "w:dstrike" => a.dstrike = Some(on(p)),
            // All capitals win over small ones, whichever comes first.
            "w:caps" => {
                if on(p) {
                    a.caps = Some(Caps::All);
                } else if a.caps != Some(Caps::Small) {
                    a.caps = Some(Caps::Normal);
                }
            }
            "w:smallCaps" => {
                if a.caps != Some(Caps::All) {
                    a.caps = Some(if on(p) { Caps::Small } else { Caps::Normal });
                }
            }
            "w:vanish" => a.hidden = Some(on(p)),
            "w:spacing" => a.spacing = num(val(p)).map(|v| v.clamp(-(MAX_SPACING as i64), MAX_SPACING as i64) as i16),
            "w:w" => a.scale = num(val(p)).map(|v| v.clamp(*SCALE_RANGE.start() as i64, *SCALE_RANGE.end() as i64) as u16),
            "w:outline" | "w:shadow" | "w:emboss" | "w:imprint" => {
                let bit = match p.name.as_str() {
                    "w:outline" => EFFECT_OUTLINE,
                    "w:shadow" => EFFECT_SHADOW,
                    "w:emboss" => EFFECT_EMBOSS,
                    _ => EFFECT_ENGRAVE,
                };
                let was = a.effects.unwrap_or(0);
                a.effects = Some(if on(p) { was | bit } else { was & !bit });
            }
            "w:sz" => a.size = num(val(p)).map(|v| v.clamp(2, 3276) as u16),
            "w:color" => a.color = color(val(p)),
            "w:highlight" => a.highlight = val(p).and_then(highlight),
            "w:shd" => {
                if a.highlight.is_none() {
                    a.highlight = color(p.attr("w:fill"));
                }
            }
            "w:rFonts" => {
                if let Some(f) = p.attr("w:ascii").or_else(|| p.attr("w:hAnsi")) {
                    a.family = Some(Arc::from(&f[..f.len().min(255)]));
                }
            }
            "w:bCs" | "w:iCs" | "w:szCs" | "w:noProof" | "w:kern" | "w:rStyle" | "w:position" | "w:webHidden" | "w:specVanish" | "w:rtl" | "w:cs" | "w:eastAsianLayout" | "w:effect" | "w:ligatures" | "w:numForm" | "w:numSpacing" | "w:stylisticSets" | "w:cntxtAlts" | "w:snapToGrid" | "w:fitText" => {}
            "w:lang" => a.lang_ea = p.attr("w:eastAsia").and_then(lang_tag),
            "w:vertAlign" => {
                a.vert = match val(p) {
                    Some("superscript") => Some(VertAlign::Super),
                    Some("subscript") => Some(VertAlign::Sub),
                    Some("baseline") => Some(VertAlign::Baseline),
                    _ => None,
                }
            }
            "w:bdr" => rep.note(Kind::Approximate, "borders round text (dropped)"),
            "w:em" => rep.note(Kind::Approximate, "emphasis marks (dropped)"),
            _ => {}
        }
    }
    a
}

/// Paragraph properties (`w:pPr`), without the style, list and section.
fn ppr(e: &El, _rep: &mut Report) -> ParaProps {
    let mut p = ParaProps::default();
    for x in e.els() {
        match x.name.as_str() {
            "w:jc" => {
                p.align = match val(x) {
                    Some("left" | "start") => Some(Align::Start),
                    Some("center") => Some(Align::Center),
                    Some("right" | "end") => Some(Align::End),
                    Some("both" | "distribute" | "lowKashida" | "mediumKashida" | "highKashida" | "thaiDistribute") => Some(Align::Justify),
                    _ => None,
                }
            }
            "w:ind" => {
                p.indent_start = twips(x.attr("w:left").or_else(|| x.attr("w:start")));
                p.indent_end = twips(x.attr("w:right").or_else(|| x.attr("w:end")));
                if let Some(h) = twips(x.attr("w:hanging")) {
                    p.first_line = Some(-h);
                } else if let Some(f) = twips(x.attr("w:firstLine")) {
                    p.first_line = Some(f);
                }
            }
            "w:spacing" => {
                p.space_before = twips(x.attr("w:before")).map(|v| v.max(0));
                p.space_after = twips(x.attr("w:after")).map(|v| v.max(0));
                if let Some(line) = num(x.attr("w:line")) {
                    p.line_spacing = Some(match x.attr("w:lineRule") {
                        Some("exact") => LineSpacing::Exact(line.clamp(20, 31680) as i32),
                        Some("atLeast") => LineSpacing::AtLeast(line.clamp(0, 31680) as i32),
                        _ => LineSpacing::Multiple((line * 100 / 240).clamp(25, 1000) as u16),
                    });
                }
            }
            "w:keepNext" => p.keep_with_next = Some(on(x)),
            "w:keepLines" => p.keep_together = Some(on(x)),
            "w:bidi" => p.rtl = Some(on(x)),
            "w:pageBreakBefore" => p.page_break_before = Some(on(x)),
            "w:widowControl" => p.widows = Some(on(x)),
            "w:outlineLvl" => p.outline_level = num(val(x)).filter(|v| (0..9).contains(v)).map(|v| v as u8 + 1),
            "w:pStyle" | "w:numPr" | "w:sectPr" | "w:rPr" | "w:contextualSpacing" | "w:snapToGrid" | "w:autoSpaceDE" | "w:autoSpaceDN" | "w:adjustRightInd" | "w:textAlignment" | "w:kinsoku" | "w:wordWrap" | "w:overflowPunct" | "w:topLinePunct" => {}
            "w:suppressAutoHyphens" => p.hyphenate = Some(!on(x)),
            "w:suppressLineNumbers" => p.line_numbers = Some(!on(x)),
            "w:tabs" => p.tabs = Some(tab_stops(x).0),
            "w:pBdr" => {
                let side = |n: &str| x.child(n).and_then(border);
                p.borders = Some(ParaBorders { top: side("w:top"), bottom: side("w:bottom"), start: side("w:left").or_else(|| side("w:start")), end: side("w:right").or_else(|| side("w:end")), between: side("w:between") });
            }
            "w:shd" => p.shading = Some(shading(x)),
            "w:framePr" => match x.attr("w:dropCap") {
                Some(k @ ("drop" | "margin")) => {
                    let lines = num(x.attr("w:lines")).unwrap_or(3).clamp(*DROP_CAP_LINES.start() as i64, *DROP_CAP_LINES.end() as i64) as u8;
                    let distance = twips(x.attr("w:hSpace")).unwrap_or(0).max(0);
                    p.drop_cap = Some(Some(DropCap { lines, distance, margin: k == "margin" }));
                }
                // Other frames: the paragraph reader makes them text boxes.
                _ => {}
            },
            _ => {}
        }
    }
    p
}

/// A border side (`w:top` and the rest); `nil` and `none` are no border.
fn border(e: &El) -> Option<Border> {
    let style = match val(e)? {
        "nil" | "none" => return None,
        "double" | "thinThickSmallGap" | "thickThinSmallGap" | "thinThickMediumGap" | "thickThinMediumGap" | "thinThickLargeGap" | "thickThinLargeGap" | "triple" | "doubleWave" => BorderStyle::Double,
        "dotted" => BorderStyle::Dotted,
        "dashed" | "dashSmallGap" | "dotDash" | "dotDotDash" | "dashDotStroked" => BorderStyle::Dashed,
        "thick" => BorderStyle::Thick,
        _ => BorderStyle::Single,
    };
    let width = num(e.attr("w:sz")).unwrap_or(4).clamp(1, 96) as u16;
    let space = num(e.attr("w:space")).unwrap_or(0).clamp(0, 31) as u16;
    Some(Border { style, width, color: color(e.attr("w:color")), space })
}

/// A `w:tblBorders` (or a style's): sides by their start/end or left/right
/// names, and the inside rules.
fn table_borders(e: &El) -> TableBorders {
    let side = |a: &str, b: &str| e.child(a).or_else(|| e.child(b)).and_then(border);
    TableBorders { top: side("w:top", "w:top"), bottom: side("w:bottom", "w:bottom"), start: side("w:start", "w:left"), end: side("w:end", "w:right"), inside_h: side("w:insideH", "w:insideH"), inside_v: side("w:insideV", "w:insideV") }
}

/// A cell's own borders (`w:tcBorders`): a side named `nil` is none.
fn cell_borders(e: &El) -> CellBorders {
    let side = |a: &str, b: &str| e.child(a).or_else(|| e.child(b)).map(border);
    CellBorders { top: side("w:top", "w:top"), bottom: side("w:bottom", "w:bottom"), start: side("w:start", "w:left"), end: side("w:end", "w:right") }
}

/// Cell margins (`w:tblCellMar`, `w:tcMar`) over `base`, twips.
fn cell_margins(e: &El, base: CellPad) -> CellPad {
    let side = |a: &str, b: &str, d: u16| e.child(a).or_else(|| e.child(b)).filter(|x| x.attr("w:type").is_none_or(|t| t == "dxa")).and_then(|x| num(x.attr("w:w"))).map_or(d, |v| v.clamp(0, MAX_CELL_PAD as i64) as u16);
    CellPad { top: side("w:top", "w:top", base.top), bottom: side("w:bottom", "w:bottom", base.bottom), start: side("w:start", "w:left", base.start), end: side("w:end", "w:right", base.end) }
}

/// Word's cell margins when a table names none.
const WORD_PAD: CellPad = CellPad { top: 0, bottom: 0, start: 108, end: 108 };

/// `w:tblLook`'s parts as `LOOK_*` bits: from its attributes, or the
/// older hex value.
fn table_look(e: &El) -> u8 {
    let bit = |name: &str, mask: u16| -> Option<bool> { e.attr(name).map(|v| v == "1" || v == "true").or_else(|| e.attr("w:val").and_then(|v| u16::from_str_radix(v, 16).ok()).map(|v| v & mask != 0)) };
    let mut look = 0;
    if bit("w:firstRow", 0x20).unwrap_or(true) {
        look |= LOOK_HEADER;
    }
    if bit("w:lastRow", 0x40).unwrap_or(false) {
        look |= LOOK_TOTAL;
    }
    if bit("w:firstColumn", 0x80).unwrap_or(true) {
        look |= LOOK_FIRST_COLUMN;
    }
    if bit("w:lastColumn", 0x100).unwrap_or(false) {
        look |= LOOK_LAST_COLUMN;
    }
    if !bit("w:noHBand", 0x200).unwrap_or(false) {
        look |= LOOK_BANDED_ROWS;
    }
    if !bit("w:noVBand", 0x400).unwrap_or(true) {
        look |= LOOK_BANDED_COLUMNS;
    }
    look
}

/// A table style (`w:style w:type="table"`) over its parent's look.
fn table_style(s: &El, base: Option<&TableStyle>) -> TableStyle {
    let mut t = base.cloned().unwrap_or_default();
    if let Some(b) = s.child("w:tblPr").and_then(|p| p.child("w:tblBorders")) {
        t.borders = table_borders(b);
    }
    if let Some(c) = s.child("w:tcPr").and_then(|p| p.child("w:shd")).and_then(shading) {
        t.shading = Some(c);
    }
    for x in s.children("w:tblStylePr") {
        let region = match x.attr("w:type") {
            Some("firstRow") => &mut t.header,
            Some("lastRow") => &mut t.total,
            Some("firstCol") => &mut t.first_col,
            Some("lastCol") => &mut t.last_col,
            Some("band1Horz") => {
                t.band_row = x.child("w:tcPr").and_then(|p| p.child("w:shd")).and_then(shading).or(t.band_row);
                continue;
            }
            Some("band1Vert") => {
                t.band_col = x.child("w:tcPr").and_then(|p| p.child("w:shd")).and_then(shading).or(t.band_col);
                continue;
            }
            _ => continue,
        };
        let under = x.attr("w:type") != Some("lastRow");
        if let Some(c) = x.child("w:tcPr").and_then(|p| p.child("w:shd")).and_then(shading) {
            region.shading = Some(c);
        }
        if let Some(r) = x.child("w:rPr") {
            if let Some(b) = r.child("w:b") {
                region.bold = on(b);
            }
            if let Some(c) = r.child("w:color").and_then(|c| color(c.attr("w:val"))) {
                region.color = Some(c);
            }
        }
        if let Some(b) = x.child("w:tcPr").and_then(|p| p.child("w:tcBorders")) {
            let rule = b.child(if under { "w:bottom" } else { "w:top" }).and_then(border);
            if rule.is_some() {
                region.rule = rule;
            }
        }
    }
    t
}

/// A `w:shd`'s colour: the fill, or a solid pattern's colour.
fn shading(e: &El) -> Option<u32> {
    match val(e) {
        Some("solid") => color(e.attr("w:color")).or(Some(0)),
        _ => color(e.attr("w:fill")),
    }
}

/// `under` with the fields `over` sets replaced.
fn props_over(over: &ParaProps, under: &ParaProps) -> ParaProps {
    over.over(under)
}

/// Reads `<w:footnotePr>` or `<w:endnotePr>` into `NoteSettings`.
fn read_note_pr(el: &El, default: NoteSettings) -> NoteSettings {
    let mut s = default;
    if let Some(fmt) = el.child("w:numFmt").and_then(val) {
        s.format = match fmt {
            "decimal" => NoteNumFormat::Decimal,
            "lowerRoman" => NoteNumFormat::LowerRoman,
            "upperRoman" => NoteNumFormat::UpperRoman,
            "lowerLetter" => NoteNumFormat::LowerLetter,
            "upperLetter" => NoteNumFormat::UpperLetter,
            "chicago" => NoteNumFormat::Symbol,
            _ => s.format,
        };
    }
    if let Some(st) = el.child("w:numStart").and_then(val).and_then(|v| v.parse::<u32>().ok()) {
        s.start = st.clamp(1, MAX_LIST_START);
    }
    if let Some(rs) = el.child("w:numRestart").and_then(val) {
        s.restart = match rs {
            "continuous" => NoteRestart::Continuous,
            "eachSect" => NoteRestart::Section,
            "eachPage" => NoteRestart::Page,
            _ => s.restart,
        };
    }
    s
}

/// Reads `<w:footnote w:type="separator">` / `<w:endnote w:type="separator">`.
fn read_note_separator(sep: &El) -> NoteSeparator {
    if sep.find("w:separator").is_some() {
        NoteSeparator::Standard
    } else if let Some(b) = sep.find("w:pBdr").and_then(|p| p.child("w:bottom")) {
        match b.attr("w:val") {
            Some("none" | "nil") => NoteSeparator::None,
            Some("double") => NoteSeparator::Double,
            _ => NoteSeparator::FullWidth,
        }
    } else {
        NoteSeparator::None
    }
}

/// A `w:sectPr`'s columns and how its section starts.
fn sect_settings(s: &El) -> Section {
    let start = match s.child("w:type").and_then(val) {
        Some("continuous") | Some("nextColumn") => SectionStart::Continuous,
        Some("oddPage") => SectionStart::OddPage,
        Some("evenPage") => SectionStart::EvenPage,
        _ => SectionStart::NextPage,
    };
    let mut x = Section { start, ..Section::default() };
    if let Some(c) = s.child("w:cols") {
        // Columns of their own widths come out equal.
        let n = num(c.attr("w:num")).or_else(|| Some(c.children("w:col").count() as i64).filter(|&n| n > 0)).unwrap_or(1);
        x.columns = n.clamp(1, MAX_COLUMNS as i64) as u8;
        x.gap = twips(c.attr("w:space")).unwrap_or(720).clamp(0, 2880);
        x.rule = matches!(c.attr("w:sep"), Some("1" | "true" | "on"));
    }
    let fn_pr = s.child("w:footnotePr");
    let en_pr = s.child("w:endnotePr");
    if fn_pr.is_some() || en_pr.is_some() {
        let mut no = NoteOptions::default();
        if let Some(f) = fn_pr {
            no.footnote = read_note_pr(f, no.footnote);
        }
        if let Some(e) = en_pr {
            no.endnote = read_note_pr(e, no.endnote);
        }
        x.notes = Some(no);
    }
    x
}

/// A `w:sectPr`'s page size and margins (the model's defaults where it
/// gives none).
fn page_setup(s: &El) -> PageSetup {
    let mut g = PageSetup::default();
    if let Some(sz) = s.child("w:pgSz") {
        g.width = twips(sz.attr("w:w")).unwrap_or(g.width).clamp(1440, 31680 * 2);
        g.height = twips(sz.attr("w:h")).unwrap_or(g.height).clamp(1440, 31680 * 2);
    }
    if let Some(m) = s.child("w:pgMar") {
        let t = |k: &str, d: i32| twips(m.attr(k)).map(|v| v.abs()).unwrap_or(d).min(31680);
        g.margin_top = t("w:top", g.margin_top);
        g.margin_bottom = t("w:bottom", g.margin_bottom);
        g.margin_start = t("w:left", g.margin_start);
        g.margin_end = t("w:right", g.margin_end);
    }
    g
}

/// A `w:tabs`: its stops, in order, and the positions it clears.
fn tab_stops(e: &El) -> (Vec<TabStop>, Vec<i32>) {
    let mut v = Vec::new();
    let mut clears = Vec::new();
    for t in e.children("w:tab") {
        let Some(pos) = twips(t.attr("w:pos")) else { continue };
        let align = match t.attr("w:val") {
            Some("clear") => {
                clears.push(pos);
                continue;
            }
            Some("center") => TabAlign::Center,
            Some("right" | "end") => TabAlign::End,
            Some("decimal") => TabAlign::Decimal,
            // A bar tab draws a line; kept as a plain stop.
            _ => TabAlign::Start,
        };
        let leader = match t.attr("w:leader") {
            Some("dot" | "middleDot") => Leader::Dots,
            Some("hyphen") => Leader::Dashes,
            Some("underscore" | "heavy") => Leader::Line,
            _ => Leader::None,
        };
        if pos >= 0 && v.len() < MAX_TABS {
            v.push(TabStop { pos, align, leader });
        }
    }
    v.sort_by_key(|s: &TabStop| s.pos);
    v.dedup_by_key(|s| s.pos);
    (v, clears)
}

/// List kinds by numbering id and level, and each list's definition.
struct Numbering {
    kinds: HashMap<(String, u8), ListKind>,
    defs: HashMap<u32, ListDef>,
}

/// A `w:lvl`'s format, label, start and indents.
fn list_level(l: &El, level: u8) -> (ListKind, ListLevel) {
    let fmt = l.child("w:numFmt").and_then(val).unwrap_or("decimal");
    let format = match fmt {
        "bullet" => NumFormat::Bullet,
        "none" => NumFormat::None,
        "decimalZero" => NumFormat::DecimalZero,
        "lowerLetter" => NumFormat::LowerLetter,
        "upperLetter" => NumFormat::UpperLetter,
        "lowerRoman" => NumFormat::LowerRoman,
        "upperRoman" => NumFormat::UpperRoman,
        _ => NumFormat::Decimal,
    };
    let kind = if matches!(format, NumFormat::Bullet | NumFormat::None) { ListKind::Bullet } else { ListKind::Numbered };
    let mut lv = ListLevel::builtin(kind, level);
    lv.format = format;
    if let Some(t) = l.child("w:lvlText").and_then(val) {
        // Symbol-font bullets are private-use characters: a plain bullet.
        let t: String = t.chars().map(|c| if ('\u{f000}'..='\u{f0ff}').contains(&c) { '•' } else { c }).collect();
        lv.text = t.into();
    }
    if let Some(v) = num(l.child("w:start").and_then(val)) {
        lv.start = v.clamp(0, MAX_LIST_START as i64) as u32;
    }
    if let Some(ind) = l.child("w:pPr").and_then(|p| p.child("w:ind")) {
        if let Some(v) = twips(ind.attr("w:left").or_else(|| ind.attr("w:start"))) {
            lv.indent = v;
        }
        if let Some(h) = twips(ind.attr("w:hanging")) {
            lv.hang = h.max(0);
        } else if ind.attr("w:firstLine").is_some() {
            lv.hang = 0;
        }
    }
    (kind, lv.bounded())
}

impl Numbering {
    fn read(e: Option<&El>) -> Numbering {
        let mut kinds = HashMap::new();
        let mut defs = HashMap::new();
        let Some(e) = e else { return Numbering { kinds, defs } };
        let mut abs: HashMap<String, Vec<(u8, ListKind, ListLevel)>> = HashMap::new();
        for a in e.children("w:abstractNum") {
            let Some(id) = a.attr("w:abstractNumId") else { continue };
            let mut lv = Vec::new();
            for l in a.children("w:lvl").take(MAX_LIST_LEVEL as usize + 1) {
                let level = num(l.attr("w:ilvl")).unwrap_or(0).clamp(0, MAX_LIST_LEVEL as i64) as u8;
                let (k, x) = list_level(l, level);
                lv.push((level, k, x));
            }
            abs.insert(id.to_string(), lv);
        }
        for n in e.children("w:num") {
            let (Some(id), Some(a)) = (n.attr("w:numId"), n.child("w:abstractNumId").and_then(val)) else { continue };
            let Ok(nid) = id.parse::<u32>() else { continue };
            let levels = abs.get(a).map(Vec::as_slice).unwrap_or(&[]);
            let mut def = ListDef::builtin(levels.first().map_or(ListKind::Numbered, |x| x.1));
            for (l, k, x) in levels {
                kinds.insert((id.to_string(), *l), *k);
                def.levels[*l as usize] = x.clone();
            }
            // A list's own overrides: a new start, or a whole level.
            for o in n.children("w:lvlOverride") {
                let Some(l) = num(o.attr("w:ilvl")).filter(|l| (0..=MAX_LIST_LEVEL as i64).contains(l)).map(|l| l as u8) else { continue };
                if let Some(x) = o.child("w:lvl") {
                    let (k, x) = list_level(x, l);
                    kinds.insert((id.to_string(), l), k);
                    def.levels[l as usize] = x;
                }
                if let Some(v) = num(o.child("w:startOverride").and_then(val)) {
                    def.levels[l as usize].start = v.clamp(0, MAX_LIST_START as i64) as u32;
                }
            }
            if !levels.is_empty() && defs.len() < officina_text::model::MAX_LIST_DEFS {
                defs.insert(nid, def);
            }
        }
        Numbering { kinds, defs }
    }

    fn list(&self, numpr: &El) -> Option<Option<ListRef>> {
        let id = numpr.child("w:numId").and_then(val)?;
        if id == "0" {
            return Some(None);
        }
        let level = numpr.child("w:ilvl").and_then(|e| num(val(e))).unwrap_or(0).clamp(0, MAX_LIST_LEVEL as i64) as u8;
        let kind = self.kinds.get(&(id.to_string(), level)).copied().unwrap_or(ListKind::Numbered);
        let n: u32 = id.parse().unwrap_or(1);
        Some(Some(ListRef { id: n, kind, level }))
    }
}

struct Reader<'a> {
    archive: &'a Archive<'a>,
    doc: TextDoc,
    rep: Report,
    styles: HashMap<String, StyleId>,
    numbering: Numbering,
    rels: HashMap<String, (String, String, bool)>,
    images: HashMap<String, u32>,
    next_table: u32,
    /// Table styles' names by style id.
    table_styles: HashMap<String, Arc<str>>,
    pictures: u64,
    /// The settings turn on separate even-page headers and footers.
    even_odd: bool,
    /// A dropped capital's own paragraph just read (block, drop, its text
    /// and runs), waiting for the paragraph it drops into.
    drop: Option<(usize, DropCap, String, Vec<(u32, u32)>)>,
    /// Framed paragraphs being read (Word's frames): their first block and
    /// their `w:framePr`; they become a text box in the next paragraph.
    frame: Option<(usize, El)>,
    /// Text boxes met in the paragraph being read; their paragraphs follow it.
    boxes: Vec<El>,
    box_depth: usize,
    /// The theme (colours, line widths) shapes' style references name.
    theme: Option<(officina_slides::model::Theme, Vec<i64>)>,
    /// Shapes' text to read once the body is read: shape, `w:txbxContent`,
    /// the style's text colour.
    shape_text: Vec<(u32, Vec<usize>, El, Option<u32>)>,
    /// Reading a shape's text (which holds no shapes).
    in_shape: bool,
    /// Footnotes and endnotes by their `w:id`, and the relationships of their parts.
    foot_xml: HashMap<String, El>,
    end_xml: HashMap<String, El>,
    foot_rels: HashMap<String, (String, String, bool)>,
    end_rels: HashMap<String, (String, String, bool)>,
    /// Notes anchored in the text, read after it.
    pending: Vec<(NoteId, NoteKind, String)>,
    in_note: bool,
    /// The header's and footer's parts, read for their paragraphs last.
    margin_parts: Vec<(usize, bool, String)>,
    /// Comments by their `w:id`, and (from commentsExtended.xml) the `w:id`
    /// each answers and whether it is resolved.
    comment_xml: HashMap<String, El>,
    comment_parent: HashMap<String, String>,
    comment_done: HashMap<String, bool>,
    /// Comments met in the text: `w:id` → ours.
    comment_ids: HashMap<String, CommentId>,
    /// The comments over the text being read, sorted.
    active: Vec<CommentId>,
    /// Tracked changes: our revision for each author; the insertion being
    /// read; the break before the next paragraph inserted; deleted text read
    /// inline (made tombstones after the text); deleted paragraph marks.
    revs: HashMap<String, RevId>,
    ins: Option<RevId>,
    break_rev: Option<(RevId, Option<CellRef>)>,
    dels: Vec<((usize, u32), (usize, u32), RevId)>,
    del_marks: Vec<(usize, RevId)>,
    /// Note/margin local deletions (paragraph offset relative to current note/margin).
    sub_dels: Option<Vec<((usize, u32), (usize, u32), RevId)>>,
    sub_base: usize,
    sub_del_marks: Vec<(usize, RevId)>,
    /// Cross-references: bookmark names fields refer to (by index, see
    /// [`fields::UNBOUND`]), what each showed, bookmarks met and not yet
    /// on a paragraph, and the paragraph each bookmark is on.
    ref_names: Vec<String>,
    ref_index: HashMap<String, u64>,
    ref_shown: HashMap<Field, String>,
    open_marks: Vec<(String, u32, bool)>,
    marks: HashMap<String, BlockId>,
    note_marks: HashMap<String, NoteId>,
    /// Bibliography sources loaded from `customXml/*` by citation tag.
    source_tags: HashMap<String, SourceId>,
    /// Sections: the block the current one starts at, and the page sizes of
    /// those before the last.
    sec_from: usize,
    /// Each section read: its first block, settings and page setup.
    secs: Vec<(Option<usize>, Section, PageSetup)>,
}

/// A comment's text: a line a paragraph.
fn comment_text(e: &El) -> String {
    fn walk(e: &El, out: &mut String, depth: usize) {
        for x in e.els() {
            if out.len() > MAX_COMMENT_TEXT || depth > 32 {
                return;
            }
            match x.name.as_str() {
                "w:t" => out.push_str(&x.text()),
                "w:tab" => out.push('\t'),
                "w:br" | "w:cr" => out.push(' '),
                "w:p" => {
                    let mut line = String::new();
                    walk(x, &mut line, depth + 1);
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(&line);
                }
                "w:delText" | "w:instrText" | "w:del" => {}
                _ => walk(x, out, depth + 1),
            }
        }
    }
    let mut out = String::new();
    walk(e, &mut out, 0);
    let mut end = out.len().min(MAX_COMMENT_TEXT);
    while !out.is_char_boundary(end) {
        end -= 1;
    }
    out.truncate(end);
    out
}

/// The elements named `name` among `e`'s children, looking through content
/// controls and custom XML wrappers (rows and cells can sit in them).
fn wrapped<'a>(e: &'a El, name: &str, out: &mut Vec<&'a El>, depth: usize) {
    for x in e.els() {
        if x.name == name {
            out.push(x);
        } else if depth < 16 {
            match x.name.as_str() {
                "w:sdt" => {
                    if let Some(c) = x.child("w:sdtContent") {
                        wrapped(c, name, out, depth + 1);
                    }
                }
                "w:customXml" | "w:ins" | "w:moveTo" => wrapped(x, name, out, depth + 1),
                _ => {}
            }
        }
    }
}

/// Whether a VML element is Word's watermark (by the names Word gives it).
fn is_watermark(e: &El) -> bool {
    e.name == "v:shape" && [e.attr("id"), e.attr("o:spid")].into_iter().flatten().any(|n| n.contains("PowerPlusWaterMarkObject") || n.contains("WordPictureWatermark"))
}

fn all_of<'a>(e: &'a El, name: &str, out: &mut Vec<&'a El>, depth: usize) {
    for x in e.els() {
        if out.len() >= 64 || depth > 64 {
            return;
        }
        if x.name == name {
            out.push(x);
        } else {
            all_of(x, name, out, depth + 1);
        }
    }
}

/// What a paragraph is being built of.
#[derive(Default)]
struct Para {
    /// At least one character was emitted inside a TOC result.
    has_toc_result: bool,
    has_index_result: bool,
    has_bib_result: bool,
    figure_list: Option<CaptionKind>,
    text: String,
    runs: Vec<(u32, CharAttrs)>,
    /// The deletion being read, and the deleted text read: (from, to, revision).
    del: Option<RevId>,
    dels: Vec<(u32, u32, RevId)>,
}

impl Para {
    fn push(&mut self, s: &str, a: &CharAttrs, field: &FieldState) {
        if s.is_empty() {
            return;
        }
        self.has_toc_result |= field.in_toc();
        self.has_index_result |= field.in_index();
        self.has_bib_result |= field.in_bib();
        self.figure_list = self.figure_list.or_else(|| field.stack.iter().rev().find_map(|f| f.figure_list));
        let at = self.text.len() as u32;
        if self.runs.last().map(|r| &r.1) != Some(a) {
            self.runs.push((at, a.clone()));
        }
        self.text.push_str(s);
        if let Some(r) = self.del {
            let end = self.text.len() as u32;
            match self.dels.last_mut() {
                Some(l) if l.1 == at && l.2 == r => l.1 = end,
                _ => self.dels.push((at, end, r)),
            }
        }
    }
}

impl<'a> Reader<'a> {
    fn read_styles(&mut self, e: Option<&El>) {
        let Some(e) = e else { return };
        let mut defaults_p = ParaProps::default();
        let mut defaults_c = CharAttrs::default();
        if let Some(d) = e.child("w:docDefaults") {
            if let Some(p) = d.child("w:pPrDefault").and_then(|x| x.child("w:pPr")) {
                defaults_p = ppr(p, &mut self.rep);
            }
            if let Some(r) = d.child("w:rPrDefault").and_then(|x| x.child("w:rPr")) {
                defaults_c = rpr(r, &mut self.rep);
            }
        }
        // Ids first, so a style can name a parent defined after it.
        let builtin = |name: &str| -> Option<&'static str> {
            Some(match name.to_ascii_lowercase().as_str() {
                "normal" => "Normal",
                "title" => "Title",
                "heading 1" => "Heading 1",
                "heading 2" => "Heading 2",
                "heading 3" => "Heading 3",
                _ => return None,
            })
        };
        let mut list: Vec<(&El, String, StyleKind)> = Vec::new();
        let mut table_els: Vec<(String, Arc<str>, &El)> = Vec::new();
        for s in e.children("w:style") {
            let kind = match s.attr("w:type") {
                Some("paragraph") => StyleKind::Para,
                Some("character") => StyleKind::Char,
                Some("table") => {
                    if let Some(id) = s.attr("w:styleId") {
                        let name = s.child("w:name").and_then(val).unwrap_or(id);
                        table_els.push((id.to_string(), Arc::<str>::from(&name[..name.len().min(255)]), s));
                    }
                    continue;
                }
                _ => continue,
            };
            let Some(id) = s.attr("w:styleId") else { continue };
            let name = s.child("w:name").and_then(val).unwrap_or(id).to_string();
            let sid = match builtin(&name).filter(|_| kind == StyleKind::Para).and_then(|b| self.doc.styles.by_name(b)) {
                Some(k) => k,
                None => {
                    if self.doc.styles.styles.len() >= MAX_STYLES || self.doc.styles.by_name(&name).is_some() {
                        continue;
                    }
                    let n = self.doc.styles.styles.len() as StyleId;
                    self.doc.styles.styles.push(Style { name: Arc::from(&name[..name.len().min(255)]), kind, parent: Some(0).filter(|_| kind == StyleKind::Para), next: None, para: ParaProps::default(), chars: CharAttrs::default() });
                    n
                }
            };
            self.styles.insert(id.to_string(), sid);
            list.push((s, name, kind));
        }
        for (s, name, _) in &list {
            let id = s.attr("w:styleId").unwrap_or("");
            let Some(&sid) = self.styles.get(id) else { continue };
            let mut para = s.child("w:pPr").map(|p| ppr(p, &mut self.rep)).unwrap_or_default();
            if let Some(n) = s.child("w:pPr").and_then(|p| p.child("w:numPr")) {
                para.list = self.numbering.list(n);
            }
            let mut chars = s.child("w:rPr").map(|r| rpr(r, &mut self.rep)).unwrap_or_default();
            let parent = s.child("w:basedOn").and_then(val).and_then(|b| self.styles.get(b).copied()).filter(|&p| p != sid);
            let next = s.child("w:next").and_then(val).and_then(|b| self.styles.get(b).copied());
            let st = &mut self.doc.styles.styles[sid as usize];
            if sid == 0 {
                // Normal stands on the document defaults.
                para = props_over(&para, &defaults_p);
                chars = chars.over(&defaults_c);
            }
            if st.name.starts_with("Heading") && builtin(name).is_some() {
                para.outline_level = para.outline_level.or(st.para.outline_level);
            }
            st.para = para;
            st.chars = chars;
            if sid != 0 {
                st.parent = parent.or(if st.kind == StyleKind::Para { Some(0) } else { None });
            }
            st.next = next.or(st.next);
        }
        // Table styles, each over its parent (a chain at most 8 deep).
        for (id, name, _) in table_els.iter().take(MAX_TABLE_STYLES) {
            self.table_styles.insert(id.clone(), name.clone());
        }
        let by_id: HashMap<&str, &El> = table_els.iter().map(|(id, _, el)| (id.as_str(), *el)).collect();
        for (id, name, el) in table_els.iter().take(MAX_TABLE_STYLES) {
            let mut chain = vec![*el];
            let mut cur = *el;
            while chain.len() < 8 {
                let Some(parent) = cur.child("w:basedOn").and_then(val).filter(|p| *p != id.as_str()).and_then(|p| by_id.get(p)) else { break };
                chain.push(parent);
                cur = parent;
            }
            let mut t: Option<TableStyle> = None;
            for x in chain.iter().rev() {
                t = Some(table_style(x, t.as_ref()));
            }
            if let Some(t) = t {
                self.doc.styles.tables.insert(name.clone(), t);
            }
        }
        // A parent chain that loops is cut.
        for i in 0..self.doc.styles.styles.len() {
            let mut seen = vec![i];
            let mut k = self.doc.styles.styles[i].parent;
            while let Some(p) = k {
                if seen.contains(&(p as usize)) {
                    self.doc.styles.styles[i].parent = None;
                    break;
                }
                seen.push(p as usize);
                k = self.doc.styles.styles.get(p as usize).and_then(|s| s.parent);
            }
        }
    }

    fn picture(&mut self, drawing: &El) -> Option<ObjectRef> {
        let blip = drawing.find("a:blip")?;
        let rid = blip.attr("r:embed")?;
        let image = self.image_by_rel(rid)?;
        let ext = drawing.find("wp:extent");
        let emu = |k: &str| ext.and_then(|e| num(e.attr(k))).unwrap_or(0);
        let side = |v: i64| (v / 635).clamp(1, MAX_OBJECT_TWIPS as i64) as u32;
        let (w, h) = (emu("cx"), emu("cy"));
        let px = self.doc.images.get(image).map(|d| (d.width, d.height)).unwrap_or((96, 96));
        let (w, h) = if w > 0 && h > 0 { (side(w), side(h)) } else { (side(px.0 as i64 * 9525), side(px.1 as i64 * 9525)) };
        self.pictures += 1;
        // Notes have no page of their own to float on: in line there.
        let float = drawing.child("wp:anchor").filter(|_| !self.in_note).map(|a| self.anchor(a, h));
        Some(ObjectRef { image, width: w, height: h, float, shape: false })
    }

    /// The picture behind relationship `rid`, read once.
    fn image_by_rel(&mut self, rid: &str) -> Option<u32> {
        let (_, target, external) = self.rels.get(rid)?.clone();
        if external {
            self.rep.note(Kind::Dropped, "linked pictures (not fetched)");
            return None;
        }
        if let Some(&i) = self.images.get(&target) {
            return Some(i);
        }
        if self.images.len() >= MAX_PICTURES {
            return None;
        }
        let bytes = self.archive.read_name(&target).ok().flatten()?;
        if bytes.is_empty() || bytes.len() > MAX_PICTURE {
            return None;
        }
        let Some((bytes, w, h)) = crate::raster::normalize(bytes) else {
            self.rep.note_at(Kind::Dropped, "pictures in formats not shown (PICT, damaged TIFF or SVG)", || target.clone());
            return None;
        };
        let i = self.doc.images.add(ImageData { bytes: Arc::from(bytes), width: w, height: h });
        self.images.insert(target.clone(), i);
        Some(i)
    }

    /// A VML picture or shape (`w:pict`, or an embedded object's picture):
    /// its first shape, sized and placed by its style. Text boxes take
    /// their `w:txbxContent` as the shape's text (read after the body),
    /// WordArt its string; a picture its `v:imagedata`.
    fn vml(&mut self, pict: &El, field: &FieldState) -> Option<ObjectRef> {
        const SHAPES: [&str; 7] = ["v:shape", "v:rect", "v:roundrect", "v:oval", "v:line", "v:image", "v:group"];
        let sh = pict.els().find(|e| SHAPES.contains(&e.name.as_str()))?;
        if is_watermark(sh) {
            // Read as the document's (see `watermark_in`).
            return None;
        }
        if sh.name == "v:group" {
            let style = vml_style(sh.attr("style").unwrap_or(""));
            let has_img = sh.els().any(|e| e.child("v:imagedata").is_some());
            let has_shape = sh.els().any(|e| SHAPES[..6].contains(&e.name.as_str()) && e.child("v:imagedata").is_none());
            if has_img && !has_shape {
                self.rep.note(Kind::Approximate, "grouped VML shapes (the first kept)");
                let kid = sh.els().find(|e| SHAPES[..6].contains(&e.name.as_str()))?;
                return self.vml_shape(kid, &style, field);
            }
            let len = |k: &str| style.get(k).and_then(|v| vml_len(v));
            let side = |v: Option<i64>| v.unwrap_or(0).clamp(1, MAX_OBJECT_TWIPS as i64) as u32;
            let (w, h) = (side(len("width")), side(len("height")));
            let sized = len("width").is_some() && len("height").is_some();
            if self.in_shape || field.in_margin || !sized {
                if sh.find("w:txbxContent").is_some() {
                    let mut b = Vec::new();
                    all_of(sh, "w:txbxContent", &mut b, 0);
                    self.rep.note(Kind::Approximate, "text boxes (their text kept after the paragraph)");
                    self.boxes.extend(b.into_iter().cloned());
                } else {
                    self.rep.note(Kind::Dropped, if sized { "VML shapes in headers, footers and shapes" } else { "VML shapes without a size" });
                }
                return None;
            }
            if self.doc.shapes.next_id() as usize >= officina_text::model::MAX_SHAPES {
                self.rep.note(Kind::Dropped, "shapes past the limit");
                return None;
            }
            let mut texts = Vec::new();
            let mut budget = officina_text::model::MAX_GROUP_SHAPES.saturating_sub(1);
            let sd = self.vml_group(sh, w, h, 0, &mut Vec::new(), &mut texts, &mut budget);
            if sd.kids.is_empty() {
                return None;
            }
            let Some(id) = self.doc.shapes.add(sd) else {
                self.rep.note(Kind::Dropped, "shapes past the limit");
                return None;
            };
            for (path, e, f) in texts {
                self.shape_text.push((id, path, e, f));
            }
            let float = if style.get("position").is_some_and(|p| p == "absolute") && !self.in_note { Some(self.vml_float(sh, &style, h)) } else { None };
            return Some(ObjectRef { image: id, width: w, height: h, float, shape: true });
        }
        let style = vml_style(sh.attr("style").unwrap_or(""));
        self.vml_shape(sh, &style, field)
    }

    fn vml_shape(&mut self, sh: &El, style: &HashMap<String, String>, field: &FieldState) -> Option<ObjectRef> {
        use officina_text::model::MAX_SHAPES;
        let len = |k: &str| style.get(k).and_then(|v| vml_len(v));
        let side = |v: Option<i64>| v.unwrap_or(0).clamp(1, MAX_OBJECT_TWIPS as i64) as u32;
        let (mut w, mut h) = (side(len("width")), side(len("height")));
        if sh.name == "v:line" {
            let pt = |k: &str| -> (i64, i64) {
                let v = sh.attr(k).unwrap_or("0,0");
                let mut it = v.split(',').map(|x| vml_len(x.trim()).unwrap_or(0));
                (it.next().unwrap_or(0), it.next().unwrap_or(0))
            };
            let (a, b) = (pt("from"), pt("to"));
            (w, h) = (side(Some((b.0 - a.0).abs())), side(Some((b.1 - a.1).abs())));
        }
        let float = if style.get("position").is_some_and(|p| p == "absolute") && !self.in_note && !self.in_shape && !field.in_margin { Some(self.vml_float(sh, style, h)) } else { None };
        // A picture: its data, if it has a part we show.
        if let Some(rid) = sh.child("v:imagedata").and_then(|d| d.attr("r:id").or_else(|| d.attr("o:relid"))) {
            if let Some(image) = self.image_by_rel(rid) {
                self.pictures += 1;
                if len("width").is_none() || len("height").is_none() {
                    let px = self.doc.images.get(image).map(|d| (d.width, d.height)).unwrap_or((96, 96));
                    (w, h) = (side(Some(px.0 as i64 * 15)), side(Some(px.1 as i64 * 15)));
                }
                return Some(ObjectRef { image, width: w, height: h, float, shape: false });
            }
            return None;
        }
        // Shapes only where the reader takes shapes, and only when sized.
        let sized = len("width").is_some() && len("height").is_some() || sh.name == "v:line";
        if self.in_shape || field.in_margin || !sized {
            if sh.find("w:txbxContent").is_some() {
                let mut b = Vec::new();
                all_of(sh, "w:txbxContent", &mut b, 0);
                self.rep.note(Kind::Approximate, "text boxes (their text kept after the paragraph)");
                self.boxes.extend(b.into_iter().cloned());
            } else {
                self.rep.note(Kind::Dropped, if sized { "VML shapes in headers, footers and shapes" } else { "VML shapes without a size" });
            }
            return None;
        }
        if self.doc.shapes.next_id() as usize >= MAX_SHAPES {
            self.rep.note(Kind::Dropped, "shapes past the limit");
            return None;
        }
        let (sd, txbx) = self.vml_shape_data(sh, style);
        let id = self.doc.shapes.add(sd)?;
        if let Some(t) = txbx {
            self.shape_text.push((id, Vec::new(), t, None));
        }
        Some(ObjectRef { image: id, width: w, height: h, float, shape: true })
    }

    fn vml_shape_data(&mut self, sh: &El, style: &HashMap<String, String>) -> (officina_text::model::ShapeData, Option<El>) {
        use officina_text::model::{Dash, Geom, ShapeData, ShapeLine, TextAnchor, DEFAULT_INSET};
        let spt = sh.attr("o:spt").and_then(|v| v.parse::<u32>().ok()).or_else(|| sh.attr("type").and_then(|t| t.rsplit("_t").next()).and_then(|n| n.parse().ok()));
        let textbox = sh.child("v:textbox");
        let geom = match sh.name.as_str() {
            "v:roundrect" => "roundRect",
            "v:oval" => "ellipse",
            "v:line" => "line",
            _ => match spt {
                Some(2) => "roundRect",
                Some(3) => "ellipse",
                Some(20 | 32) => "line",
                Some(5) => "triangle",
                Some(4) => "diamond",
                Some(1 | 202) | None => "rect",
                Some(_) if textbox.is_some() => "rect",
                Some(_) => {
                    self.rep.note(Kind::Approximate, "VML outlines drawn as rectangles");
                    "rect"
                }
            },
        };
        let mut sd = ShapeData::new(Geom::preset(geom));
        let off = |v: Option<&str>| matches!(v, Some("f" | "false" | "0"));
        sd.fill = if off(sh.attr("filled")) || geom == "line" { None } else { Some(sh.attr("fillcolor").and_then(vml_color).unwrap_or(0xFFFFFF)) };
        if let Some(f) = sh.child("v:fill") {
            if off(f.attr("on")) {
                sd.fill = None;
            } else if let Some(c) = f.attr("color").and_then(vml_color) {
                sd.fill = Some(c);
            }
            if f.attr("type").is_some_and(|t| t.starts_with("gradient")) {
                self.rep.note(Kind::Approximate, "gradient fills in documents drawn in one colour");
            }
        }
        let stroke = sh.child("v:stroke");
        sd.line = if off(sh.attr("stroked")) || stroke.is_some_and(|s| off(s.attr("on"))) {
            None
        } else {
            let color = sh.attr("strokecolor").or_else(|| stroke.and_then(|s| s.attr("color"))).and_then(vml_color).unwrap_or(0);
            let width = sh.attr("strokeweight").and_then(vml_len).unwrap_or(15).clamp(0, 2880) as i32;
            let dash = match stroke.and_then(|s| s.attr("dashstyle")) {
                Some("dot" | "shortdot") => Dash::Dot,
                Some("dash" | "shortdash") => Dash::Dash,
                Some("dashDot" | "shortdashdot") => Dash::DashDot,
                Some("longDash") => Dash::LongDash,
                _ => Dash::Solid,
            };
            Some(ShapeLine { color, width, dash, head: officina_text::model::ArrowEnd::None, tail: officina_text::model::ArrowEnd::None })
        };
        if let Some(r) = style.get("rotation").and_then(|v| v.trim_end_matches("fd").trim_end_matches("deg").trim().parse::<f64>().ok()) {
            // "fd" is sixty-five-thousand-five-hundred-and-thirty-sixths of a degree.
            let deg = if style.get("rotation").is_some_and(|v| v.ends_with("fd")) { r / 65536.0 } else { r };
            sd.rot = ((deg.rem_euclid(360.0)) * 60_000.0) as i32;
        }
        if let Some(f) = style.get("flip") {
            sd.flip_h = f.contains('x');
            sd.flip_v = f.contains('y');
        }
        sd.anchor = match style.get("v-text-anchor").map(String::as_str) {
            Some(a) if a.starts_with("middle") => TextAnchor::Middle,
            Some(a) if a.starts_with("bottom") => TextAnchor::Bottom,
            _ => TextAnchor::Top,
        };
        sd.inset = DEFAULT_INSET;
        if let Some(ins) = textbox.and_then(|t| t.attr("inset")) {
            for (i, v) in ins.split(',').take(4).enumerate() {
                if let Some(x) = vml_len(v.trim()) {
                    sd.inset[i] = x.clamp(0, 31_680) as i32;
                }
            }
        }
        // WordArt: its string as the shape's text, centred.
        if let Some(tp) = sh.child("v:textpath") {
            self.rep.note(Kind::Approximate, "WordArt drawn as plain text");
            if let Some(text) = tp.attr("string").map(|s| s.chars().take(1000).collect::<String>()) {
                let mut p = officina_text::model::Para::new(self.doc.new_id(), &text, 0);
                p.props.align = Some(Align::Center);
                sd.paras = vec![p];
                sd.anchor = TextAnchor::Middle;
            }
        }
        let txbx = textbox.and_then(|t| t.find("w:txbxContent")).cloned();
        (sd, txbx)
    }

    fn vml_group(&mut self, g: &El, w_tw: u32, h_tw: u32, depth: usize, path: &mut Vec<usize>, texts: &mut Vec<(Vec<usize>, El, Option<u32>)>, budget: &mut usize) -> officina_text::model::ShapeData {
        use officina_text::model::{Geom, ShapeData, ShapeKid, MAX_GROUP_DEPTH};
        const SHAPES: [&str; 6] = ["v:shape", "v:rect", "v:roundrect", "v:oval", "v:line", "v:image"];
        let mut sd = ShapeData::new(Geom::preset("rect"));
        let pair_f = |s: Option<&str>, def: (f64, f64)| -> (f64, f64) {
            let Some(v) = s else { return def };
            let mut it = v.split(',').map(|x| x.trim().parse::<f64>().ok().filter(|n| n.is_finite()));
            match (it.next().flatten(), it.next().flatten()) {
                (Some(a), Some(b)) => (a, b),
                _ => def,
            }
        };
        let (ox, oy) = pair_f(g.attr("coordorigin"), (0.0, 0.0));
        let (cw, ch) = pair_f(g.attr("coordsize"), (1000.0, 1000.0));
        let (cw, ch) = (if cw.abs() < 1e-6 { 1000.0 } else { cw }, if ch.abs() < 1e-6 { 1000.0 } else { ch });
        let coord = |ks: &HashMap<String, String>, key: &str, axis_tw: u32, axis_coord: f64| -> Option<f64> {
            let raw = ks.get(key)?.trim();
            if raw.find(|c: char| c.is_ascii_alphabetic() || c == '%').is_some() {
                let tw = vml_len(raw)? as f64;
                Some(tw * axis_coord / (axis_tw.max(1) as f64))
            } else {
                raw.parse::<f64>().ok().filter(|n| n.is_finite())
            }
        };
        let frac = |v: f64, o: f64, e: f64| ((v - o) * 100_000.0 / e).round().clamp(-100_000_000.0, 100_000_000.0) as i32;
        for k in g.els() {
            if *budget == 0 {
                self.rep.note(Kind::Dropped, "shapes past the limit");
                break;
            }
            if k.name == "v:group" {
                if depth + 1 >= MAX_GROUP_DEPTH {
                    self.rep.note(Kind::Dropped, "shapes past the limit");
                    continue;
                }
                *budget -= 1;
                let ks = vml_style(k.attr("style").unwrap_or(""));
                let lx = coord(&ks, "left", w_tw, cw).unwrap_or(ox);
                let ty = coord(&ks, "top", h_tw, ch).unwrap_or(oy);
                let kw = coord(&ks, "width", w_tw, cw).unwrap_or(cw).max(1.0);
                let kh = coord(&ks, "height", h_tw, ch).unwrap_or(ch).max(1.0);
                let sub_w_tw = ((kw.abs() / cw.abs()) * w_tw as f64).round().clamp(1.0, MAX_OBJECT_TWIPS as f64) as u32;
                let sub_h_tw = ((kh.abs() / ch.abs()) * h_tw as f64).round().clamp(1.0, MAX_OBJECT_TWIPS as f64) as u32;
                path.push(sd.kids.len());
                let kd = self.vml_group(k, sub_w_tw, sub_h_tw, depth + 1, path, texts, budget);
                path.pop();
                sd.kids.push(ShapeKid { x: frac(lx, ox, cw), y: frac(ty, oy, ch), w: frac(kw, 0.0, cw).max(0), h: frac(kh, 0.0, ch).max(0), shape: kd });
                continue;
            }
            if !SHAPES.contains(&k.name.as_str()) {
                continue;
            }
            if k.child("v:imagedata").is_some() {
                self.rep.note(Kind::Dropped, "pictures and objects in groups of shapes");
                continue;
            }
            let ks = vml_style(k.attr("style").unwrap_or(""));
            let (mut lx, mut ty, mut kw, mut kh) = (
                coord(&ks, "left", w_tw, cw).unwrap_or(ox),
                coord(&ks, "top", h_tw, ch).unwrap_or(oy),
                coord(&ks, "width", w_tw, cw).unwrap_or(0.0),
                coord(&ks, "height", h_tw, ch).unwrap_or(0.0),
            );
            if k.name == "v:line" {
                let pt = |attr: &str| -> (f64, f64) {
                    let v = k.attr(attr).unwrap_or("0,0");
                    let mut it = v.split(',').map(|x| x.trim());
                    let parse = |s: Option<&str>, tw: u32, c: f64| s.and_then(|s| {
                        if s.find(|ch: char| ch.is_ascii_alphabetic() || ch == '%').is_some() {
                            vml_len(s).map(|t| t as f64 * c / tw.max(1) as f64)
                        } else {
                            s.parse::<f64>().ok().filter(|n| n.is_finite())
                        }
                    }).unwrap_or(0.0);
                    (parse(it.next(), w_tw, cw), parse(it.next(), h_tw, ch))
                };
                let (a, b) = (pt("from"), pt("to"));
                lx = a.0.min(b.0);
                ty = a.1.min(b.1);
                kw = (b.0 - a.0).abs();
                kh = (b.1 - a.1).abs();
            }
            *budget -= 1;
            let (kd, txbx) = self.vml_shape_data(k, &ks);
            path.push(sd.kids.len());
            if let Some(t) = txbx {
                texts.push((path.clone(), t, None));
            }
            path.pop();
            sd.kids.push(ShapeKid { x: frac(lx, ox, cw), y: frac(ty, oy, ch), w: frac(kw, 0.0, cw).max(0), h: frac(kh, 0.0, ch).max(0), shape: kd });
        }
        sd
    }

    /// Where a VML shape with `position:absolute` floats.
    fn vml_float(&mut self, sh: &El, style: &HashMap<String, String>, h: u32) -> Float {
        let off = |k: &str| style.get(k).and_then(|v| vml_len(v)).unwrap_or(0).clamp(-(MAX_FLOAT_OFFSET as i64), MAX_FLOAT_OFFSET as i64) as i32;
        let z_behind = style.get("z-index").and_then(|z| z.trim().parse::<i64>().ok()).is_some_and(|z| z < 0);
        let wrap = match sh.child("w10:wrap").and_then(|w| w.attr("type")) {
            Some("topAndBottom") => Wrap::TopBottom,
            Some("square") => Wrap::Square,
            Some("tight" | "through") => {
                self.rep.note(Kind::Approximate, "pictures wrapped tight to their outline (wrapped square)");
                Wrap::Square
            }
            _ if z_behind => Wrap::Behind,
            _ => Wrap::InFront,
        };
        let mut f = Float { wrap, ..Float::default() };
        let rel = |v: Option<&String>, page_like: &[&str], margin_like: &[&str]| match v.map(String::as_str) {
            Some(x) if page_like.contains(&x) => Rel::Page,
            Some(x) if margin_like.contains(&x) => Rel::Margin,
            _ => Rel::Text,
        };
        f.h_rel = rel(style.get("mso-position-horizontal-relative"), &["page"], &["margin", "left-margin-area", "right-margin-area", "inner-margin-area", "outer-margin-area"]);
        f.h_align = match style.get("mso-position-horizontal").map(String::as_str) {
            Some("left" | "inside") => HAlign::Start,
            Some("center") => HAlign::Center,
            Some("right" | "outside") => HAlign::End,
            _ => {
                f.x = off("margin-left") + off("left");
                HAlign::Offset
            }
        };
        f.v_rel = rel(style.get("mso-position-vertical-relative"), &["page", "bottom-margin-area"], &["margin", "top-margin-area"]);
        let g = &self.doc.page;
        let area = if f.v_rel == Rel::Page { g.height } else { g.height - g.margin_top - g.margin_bottom };
        f.y = match style.get("mso-position-vertical").map(String::as_str) {
            Some("top") => 0,
            Some("center") => ((area - h as i32) / 2).max(0),
            Some("bottom") => (area - h as i32).max(0),
            _ => off("margin-top") + off("top"),
        };
        f
    }

    /// Whether drawing `d` is a shape this reader reads as one (not in a
    /// header, a note or another shape's text): a shape or a group of them.
    fn takes_shape(&self, d: &El, field: &FieldState) -> bool {
        !self.in_shape && !field.in_margin && d.find("a:graphicData").is_some_and(|g| g.child("wps:wsp").is_some() || g.child("wpg:wgp").is_some())
    }

    /// A drawn shape (`wps:wsp`) or group (`wpg:wgp`); text is read after
    /// the body.
    fn shape(&mut self, drawing: &El) -> Option<ObjectRef> {
        use officina_text::model::MAX_SHAPES;
        let gd = drawing.find("a:graphicData")?;
        if self.doc.shapes.next_id() as usize >= MAX_SHAPES {
            self.rep.note(Kind::Dropped, "shapes past the limit");
            return None;
        }
        let mut texts = Vec::new();
        let sd = if let Some(wsp) = gd.child("wps:wsp") {
            let (sd, t) = self.wsp(wsp);
            texts.extend(t.map(|(e, f)| (Vec::new(), e, f)));
            sd
        } else {
            let mut budget = officina_text::model::MAX_GROUP_SHAPES;
            self.group(gd.child("wpg:wgp")?, 0, &mut Vec::new(), &mut texts, &mut budget)
        };
        let ext = drawing.find("wp:extent");
        let emu = |k: &str| ext.and_then(|e| num(e.attr(k))).unwrap_or(0);
        let side = |v: i64| (v / 635).clamp(1, MAX_OBJECT_TWIPS as i64) as u32;
        let (w, h) = (side(emu("cx")), side(emu("cy")));
        let id = self.doc.shapes.add(sd)?;
        for (path, e, f) in texts {
            self.shape_text.push((id, path, e, f));
        }
        let float = drawing.child("wp:anchor").filter(|_| !self.in_note).map(|a| self.anchor(a, h));
        Some(ObjectRef { image: id, width: w, height: h, float, shape: true })
    }

    /// A group's shapes, each framed in the group's child coordinates.
    fn group(&mut self, g: &El, depth: usize, path: &mut Vec<usize>, texts: &mut Vec<(Vec<usize>, El, Option<u32>)>, budget: &mut usize) -> officina_text::model::ShapeData {
        use officina_text::model::{Geom, ShapeData, ShapeKid, MAX_GROUP_DEPTH};
        let mut sd = ShapeData::new(Geom::preset("rect"));
        let gx = g.child("wpg:grpSpPr").and_then(|p| p.child("a:xfrm"));
        if let Some(x) = gx {
            sd.rot = num(x.attr("rot")).unwrap_or(0).rem_euclid(21_600_000) as i32;
            sd.flip_h = matches!(x.attr("flipH"), Some("1") | Some("true"));
            sd.flip_v = matches!(x.attr("flipV"), Some("1") | Some("true"));
        }
        let pair = |x: Option<&El>, k: &str, a: &str, b: &str| x.and_then(|x| x.child(k)).map(|e| (num(e.attr(a)).unwrap_or(0), num(e.attr(b)).unwrap_or(0)));
        // Without child coordinates of its own, a group's shapes are placed
        // from its corner at its own scale (as Word and LibreOffice read it).
        let ch_off = pair(gx, "a:chOff", "x", "y").unwrap_or((0, 0));
        let ch_ext = pair(gx, "a:chExt", "cx", "cy").or(pair(gx, "a:ext", "cx", "cy")).unwrap_or((1, 1));
        let (ew, eh) = (ch_ext.0.max(1) as i128, ch_ext.1.max(1) as i128);
        let frac = |v: i64, o: i64, e: i128| ((v as i128 - o as i128) * 100_000 / e).clamp(-100_000_000, 100_000_000) as i32;
        for k in g.els() {
            let (kid, xf) = match k.name.as_str() {
                "wps:wsp" => {
                    let (kd, t) = self.wsp(k);
                    path.push(sd.kids.len());
                    texts.extend(t.map(|(e, f)| (path.clone(), e, f)));
                    path.pop();
                    (kd, k.child("wps:spPr").and_then(|p| p.child("a:xfrm")))
                }
                "wpg:grpSp" if depth + 1 < MAX_GROUP_DEPTH => {
                    path.push(sd.kids.len());
                    let kd = self.group(k, depth + 1, path, texts, budget);
                    path.pop();
                    (kd, k.child("wpg:grpSpPr").and_then(|p| p.child("a:xfrm")))
                }
                "pic:pic" | "wpg:graphicFrame" => {
                    self.rep.note(Kind::Dropped, "pictures and charts in groups of shapes");
                    continue;
                }
                _ => continue,
            };
            if *budget == 0 {
                self.rep.note(Kind::Dropped, "shapes past the limit");
                break;
            }
            *budget -= 1;
            let off = pair(xf, "a:off", "x", "y").unwrap_or(ch_off);
            let ext = pair(xf, "a:ext", "cx", "cy").unwrap_or((0, 0));
            sd.kids.push(ShapeKid { x: frac(off.0, ch_off.0, ew), y: frac(off.1, ch_off.1, eh), w: frac(ext.0, 0, ew).max(0), h: frac(ext.1, 0, eh).max(0), shape: kid });
        }
        sd
    }

    /// A `wps:wsp`'s outline, fill, line, turn and text box, and its text
    /// to read later (with the style's text colour).
    fn wsp(&mut self, wsp: &El) -> (officina_text::model::ShapeData, Option<(El, Option<u32>)>) {
        use officina_slides::model::{Dash as SDash, Fill};
        use officina_text::model::{Dash, Geom, ShapeData, ShapeLine, TextAnchor};
        let sp_pr = wsp.child("wps:spPr");
        let widths = self.theme.as_ref().map_or(&[][..], |t| &t.1[..]).to_vec();
        let look = crate::pptx::read::drawing_look(self.archive, &self.rels, sp_pr, wsp.child("wps:style"), &widths, &mut self.rep);
        let default_theme = officina_slides::model::Theme::default();
        let theme = self.theme.as_ref().map_or(&default_theme, |t| &t.0);
        let rgb = |c: &officina_slides::model::Color| {
            let v = officina_slides::resolve::color(theme, c);
            (v & 0xFF != 0).then_some(v >> 8)
        };
        let mut sd = ShapeData::new(look.geom.unwrap_or_else(|| Geom::preset("rect")));
        sd.fill = match &look.fill {
            Some(Fill::Solid(c)) => rgb(c),
            Some(Fill::Gradient { stops, .. }) => {
                self.rep.note(Kind::Approximate, "gradient fills in documents drawn in one colour");
                stops.get(stops.len() / 2).and_then(|g| rgb(&g.color))
            }
            Some(Fill::Picture(_)) => {
                self.rep.note(Kind::Dropped, "picture fills of shapes");
                None
            }
            _ => None,
        };
        sd.line = look.line.as_ref().and_then(|l| {
            let color = rgb(l.color.as_ref()?)?;
            let dash = match l.dash {
                SDash::Solid => Dash::Solid,
                SDash::Dot => Dash::Dot,
                SDash::Dash => Dash::Dash,
                SDash::DashDot => Dash::DashDot,
                SDash::LongDash => Dash::LongDash,
            };
            let end = |a: officina_slides::model::Arrow| {
                use officina_slides::model::Arrow as A;
                use officina_text::model::ArrowEnd as E;
                match a {
                    A::None => E::None,
                    A::Triangle => E::Triangle,
                    A::Open => E::Open,
                    A::Stealth => E::Stealth,
                    A::Diamond => E::Diamond,
                    A::Oval => E::Oval,
                }
            };
            Some(ShapeLine { color, width: (l.width / 635).clamp(0, 2880) as i32, dash, head: end(l.head), tail: end(l.tail) })
        });
        if let Some(x) = sp_pr.and_then(|s| s.child("a:xfrm")) {
            sd.rot = num(x.attr("rot")).unwrap_or(0).rem_euclid(21_600_000) as i32;
            sd.flip_h = matches!(x.attr("flipH"), Some("1") | Some("true"));
            sd.flip_v = matches!(x.attr("flipV"), Some("1") | Some("true"));
        }
        if let Some(b) = wsp.child("wps:bodyPr") {
            for (i, k) in ["lIns", "tIns", "rIns", "bIns"].into_iter().enumerate() {
                if let Some(v) = num(b.attr(k)) {
                    sd.inset[i] = (v / 635).clamp(0, 31_680) as i32;
                }
            }
            sd.anchor = match b.attr("anchor") {
                Some("ctr") => TextAnchor::Middle,
                Some("b") => TextAnchor::Bottom,
                _ => TextAnchor::Top,
            };
            if b.child("a:prstTxWarp").is_some() {
                self.rep.note(Kind::Approximate, "WordArt drawn as plain text");
            }
        }
        let font = look.font.as_ref().and_then(rgb);
        let text = wsp.child("wps:txbx").and_then(|t| t.child("w:txbxContent")).cloned().map(|t| (t, font));
        (sd, text)
    }

    /// Each shape's text: read as blocks at the end, then taken into the shape.
    fn read_shape_text(&mut self) {
        let pending = std::mem::take(&mut self.shape_text);
        if pending.is_empty() {
            return;
        }
        let was = self.in_note;
        self.in_note = true;
        self.in_shape = true;
        for (id, path, el, font) in pending {
            let before = self.doc.blocks.len();
            let mut field = FieldState::default();
            self.box_blocks(&el, &mut field, 0);
            let mut paras = Vec::new();
            while self.doc.blocks.len() > before {
                if let Some(Block::Para(mut p)) = self.doc.blocks.remove(before) {
                    p.props.section = None;
                    paras.push(p);
                }
            }
            let mut paras = officina_text::model::rows_as_lines(paras);
            if paras.len() > officina_text::model::MAX_SHAPE_PARAS {
                self.rep.note(Kind::Approximate, "very long text in shapes (cut)");
                paras.truncate(officina_text::model::MAX_SHAPE_PARAS);
            }
            // The style's text colour where the text names none.
            if let Some(c) = font {
                for p in &mut paras {
                    for r in &mut p.runs {
                        let a = self.doc.attrs.get(r.1);
                        if a.color.is_none() && !self.doc.styles.sets_color(p.style, a.style) {
                            let mut a = a.clone();
                            a.color = Some(c);
                            r.1 = self.doc.attrs.intern(a);
                        }
                    }
                }
            }
            if let Some(sd) = self.doc.shapes.get(id) {
                let mut sd = (**sd).clone();
                if let Some(k) = sd.kid_mut(&path) {
                    k.paras = paras;
                }
                self.doc.shapes.set(id, Some(sd));
            }
        }
        self.in_shape = false;
        self.in_note = was;
    }

    /// A `wp:anchor`'s position and wrap; `h` is the picture's height (twips).
    fn anchor(&mut self, a: &El, h: u32) -> Float {
        let off = |v: Option<i64>| (v.unwrap_or(0) / 635).clamp(-(MAX_FLOAT_OFFSET as i64), MAX_FLOAT_OFFSET as i64) as i32;
        let gap = ["distL", "distR", "distT", "distB"].iter().filter_map(|k| num(a.attr(k))).max().map_or(DEFAULT_FLOAT_GAP, |v| (v / 635).clamp(0, 2880) as i32);
        let wrap = if a.child("wp:wrapTopAndBottom").is_some() {
            Wrap::TopBottom
        } else if a.child("wp:wrapNone").is_some() || !["wp:wrapSquare", "wp:wrapTight", "wp:wrapThrough"].iter().any(|w| a.child(w).is_some()) {
            if matches!(a.attr("behindDoc"), Some("1" | "true" | "on")) { Wrap::Behind } else { Wrap::InFront }
        } else {
            if a.child("wp:wrapSquare").is_none() {
                self.rep.note(Kind::Approximate, "pictures wrapped tight to their outline (wrapped square)");
            }
            Wrap::Square
        };
        let mut f = Float { wrap, gap, ..Float::default() };
        if matches!(a.attr("simplePos"), Some("1" | "true" | "on")) {
            let sp = a.child("wp:simplePos");
            (f.h_rel, f.h_align, f.x, f.v_rel, f.y) = (Rel::Page, HAlign::Offset, off(sp.and_then(|p| num(p.attr("x")))), Rel::Page, off(sp.and_then(|p| num(p.attr("y")))));
            return f;
        }
        if let Some(p) = a.child("wp:positionH") {
            f.h_rel = match p.attr("relativeFrom") {
                Some("page") => Rel::Page,
                Some("margin" | "leftMargin" | "rightMargin" | "insideMargin" | "outsideMargin") => Rel::Margin,
                _ => Rel::Text,
            };
            match p.child("wp:align").map(|x| x.text()) {
                Some(t) => {
                    f.h_align = match t.trim() {
                        "center" => HAlign::Center,
                        "right" | "outside" => HAlign::End,
                        _ => HAlign::Start,
                    }
                }
                None => {
                    f.h_align = HAlign::Offset;
                    f.x = off(p.child("wp:posOffset").and_then(|x| x.text().trim().parse().ok()));
                }
            }
        }
        if let Some(p) = a.child("wp:positionV") {
            f.v_rel = match p.attr("relativeFrom") {
                Some("page" | "bottomMargin" | "insideMargin" | "outsideMargin") => Rel::Page,
                Some("margin" | "topMargin") => Rel::Margin,
                _ => Rel::Text,
            };
            match p.child("wp:align").map(|x| x.text()) {
                // Down an area as tall as the page or its text (the page as read so far).
                Some(t) => {
                    let g = &self.doc.page;
                    let area = match f.v_rel {
                        Rel::Page => g.height,
                        _ => g.height - g.margin_top - g.margin_bottom,
                    };
                    f.y = match t.trim() {
                        "center" => (area - h as i32) / 2,
                        "bottom" | "outside" => area - h as i32,
                        _ => 0,
                    }
                    .max(0);
                }
                None => f.y = off(p.child("wp:posOffset").and_then(|x| x.text().trim().parse().ok())),
            }
        }
        f
    }

    fn run_attrs(&mut self, x: &El, link: Option<&Arc<str>>, field: &FieldState) -> CharAttrs {
        let mut a = x.child("w:rPr").map(|r| rpr(r, &mut self.rep)).unwrap_or_default();
        if let Some(rs) = x.child("w:rPr").and_then(|r| r.child("w:rStyle")).and_then(val).and_then(|s| self.styles.get(s)) {
            a.style = Some(*rs);
        }
        if let Some(l) = link {
            a.link = Some(l.clone());
        } else if let Some(l) = field.stack.iter().rev().filter(|f| f.stage == Stage::Result).find_map(|f| hyperlink_field(&f.instr)) {
            // A complex HYPERLINK field: its result is the link.
            a.link = Some(l);
        }
        if !self.active.is_empty() && !self.in_note && !field.in_margin {
            a.comments = Some(self.active.as_slice().into());
        }
        a.rev = self.ins;
        // A formatting change: the attributes before it.
        if let Some(ch) = x.child("w:rPr").and_then(|r| r.child("w:rPrChange")) {
            if let Some(rev) = self.rev_of(ch) {
                let mut old = ch.child("w:rPr").map(|r| rpr(r, &mut self.rep)).unwrap_or_default();
                if let Some(rs) = ch.child("w:rPr").and_then(|r| r.child("w:rStyle")).and_then(val).and_then(|s| self.styles.get(s)) {
                    old.style = Some(*rs);
                }
                old.link = a.link.clone();
                old.comments = a.comments.clone();
                old.rev = a.rev;
                if old != a {
                    a.fmt = Some(FmtChange { rev, old: self.doc.attrs.intern(old) });
                }
            }
        }
        a
    }

    /// The runs of `e` (a paragraph or something inside one) into `p`.
    fn runs(&mut self, e: &El, p: &mut Para, link: Option<&Arc<str>>, field: &mut FieldState) {
        for x in e.els() {
            match x.name.as_str() {
                "w:r" => {
                    let a = self.run_attrs(x, link, field);
                    // Markup compatibility: the choice we read, else the fallback.
                    let mut kids: Vec<&El> = Vec::new();
                    for k in x.els() {
                        if k.name == "mc:AlternateContent" {
                            let pick = k.children("mc:Choice").find(|c| c.find("w:drawing").is_some() || c.find("w:txbxContent").is_some()).or_else(|| k.child("mc:Fallback")).or_else(|| k.child("mc:Choice"));
                            if let Some(pk) = pick {
                                kids.extend(pk.els());
                            }
                        } else {
                            kids.push(k);
                        }
                    }
                    for k in kids {
                        let as_shape = k.name == "w:drawing" && self.takes_shape(k, field);
                        // VML: a picture or shape of ours, or (in a header or
                        // another shape) its text after the paragraph.
                        let vml = if matches!(k.name.as_str(), "w:pict" | "w:object") && self.box_depth < 4 { Some(self.vml(k, field)) } else { None };
                        if let Some(o) = &vml {
                            if o.is_none() && k.name == "w:object" {
                                self.rep.note(Kind::Dropped, "embedded objects (their picture kept when there is one)");
                            }
                        }
                        if matches!(k.name.as_str(), "w:drawing") && self.box_depth < 4 && !as_shape {
                            let mut b = Vec::new();
                            all_of(k, "w:txbxContent", &mut b, 0);
                            if !b.is_empty() {
                                self.rep.note(Kind::Approximate, "text boxes (their text kept after the paragraph)");
                                self.boxes.extend(b.into_iter().cloned());
                            }
                        }
                        match k.name.as_str() {
                            "w:fldChar" => match k.attr("w:fldCharType") {
                                Some("begin") => {
                                    if field.stack.len() < MAX_FIELD_DEPTH {
                                        field.stack.push(Frame { stage: Stage::Instr, ..Default::default() });
                                    }
                                }
                                Some("separate") => {
                                    if let Some(f) = field.stack.last_mut().filter(|f| f.stage == Stage::Instr) {
                                        f.stage = Stage::Result;
                                        f.toc_result = is_toc(&f.instr);
                                        f.index_result = is_index(&f.instr);
                                        f.bib_result = is_bibliography(&f.instr);
                                        f.figure_list = figure_index(&f.instr);
                                        f.sequence = sequence_field(&f.instr);
                                        if f.toc_result && f.figure_list.is_none() && !self.in_note && !field.in_margin {
                                            if let Some((depth, show_pages)) = toc_switches(&f.instr) {
                                                if let Some(d) = depth {
                                                    self.doc.settings.toc.max_level = d;
                                                }
                                                self.doc.settings.toc.show_page_numbers = show_pages;
                                            }
                                        }
                                    }
                                }
                                Some("end") => {
                                    if let Some(f) = field.stack.pop() {
                                        if field.in_margin {
                                            if let Some(s) = page_field(&f.instr) {
                                                p.push(s, &a, field);
                                            }
                                        }
                                        if let Some(xe) = xe_field(&f.instr).filter(|_| field.live_sequences() && field.shows_result()) {
                                            let mut xa = CharAttrs::default();
                                            xa.index_entry = Some(xe);
                                            p.push(&OBJECT_CHAR.to_string(), &xa, field);
                                        } else if let Some(tag) = citation_field(&f.instr).filter(|_| field.live_sequences() && field.shows_result()) {
                                            self.push_citation(p, &a, tag, &f.result, field);
                                        } else if let Some(kind) = f.sequence.or_else(|| sequence_field(&f.instr)).filter(|_| field.live_sequences() && field.shows_result()) {
                                            let mut attrs = f.sequence_attrs.unwrap_or_else(|| a.clone());
                                            attrs.sequence = Some(kind);
                                            p.push(&OBJECT_CHAR.to_string(), &attrs, field);
                                        } else if let Some(mf) = merge_field(&f.instr).filter(|_| !self.in_shape) {
                                            let mut ma = a.clone();
                                            ma.object = None;
                                            ma.note = None;
                                            ma.field = None;
                                            ma.sequence = None;
                                            ma.index_entry = None;
                                            ma.equation = None;
                                            ma.merge_field = Some(Arc::from(mf.as_str()));
                                            p.push(&OBJECT_CHAR.to_string(), &ma, field);
                                        } else if field.live_ref(&f.instr) && field.shows_result() {
                                            self.push_ref(p, &a, &f.instr, &f.result, field);
                                        }
                                    }
                                }
                                _ => {}
                            },
                            "w:instrText" => {
                                if let Some(f) = field.stack.last_mut().filter(|f| f.stage == Stage::Instr && f.instr.len() < 4096) {
                                    f.instr.push_str(&k.text());
                                }
                            }
                            "w:t" | "w:delText" if k.name == "w:t" || p.del.is_some() => {
                                // Without xml:space="preserve" the ends' white space is
                                // layout of the XML; a line end inside is a space.
                                let t = k.text();
                                let t = if k.attr("xml:space") == Some("preserve") { t.as_str() } else { t.trim_matches(|c: char| matches!(c, ' ' | '\n' | '\r' | '\t')) };
                                let t: String = t.chars().map(|c| if matches!(c, '\n' | '\r') { ' ' } else { c }).collect();
                                if field.shows_result() {
                                    p.push(&t, &a, field);
                                } else if let Some(f) = field.stack.last_mut().filter(|f| f.sequence.is_some()) {
                                    f.sequence_attrs.get_or_insert_with(|| a.clone());
                                } else if let Some(i) = field.stack.iter().rposition(|f| f.stage == Stage::Result && (field.live_ref(&f.instr) || (field.live_sequences() && citation_field(&f.instr).is_some()))) {
                                    // A reference's or citation's result, kept to show until pages are laid out.
                                    if field.stack[i + 1..].iter().all(|f| f.stage == Stage::Result) && field.stack[i].result.len() < 1024 {
                                        field.stack[i].result.push_str(&t);
                                    }
                                }
                            }
                            "w:tab" | "w:ptab" => p.push("\t", &a, field),
                            "w:br" | "w:cr" => {
                                if k.attr("w:type") == Some("page") {
                                    p.push(&PAGE_BREAK.to_string(), &a, field);
                                } else if k.attr("w:type") == Some("column") {
                                    p.push(&COLUMN_BREAK.to_string(), &a, field);
                                } else {
                                    p.push("\u{2028}", &a, field);
                                }
                            }
                            "w:noBreakHyphen" => p.push("\u{2011}", &a, field),
                            "w:softHyphen" => p.push("\u{AD}", &a, field),
                            "w:sym" => {
                                if let Some(c) = k.attr("w:char").and_then(|c| u32::from_str_radix(c, 16).ok()).and_then(char::from_u32) {
                                    p.push(&c.to_string(), &a, field);
                                }
                            }
                            "w:drawing" => {
                                let o = if as_shape { self.shape(k) } else { self.picture(k) };
                                if let Some(o) = o {
                                    let mut pa = a.clone();
                                    pa.object = Some(o);
                                    pa.alt = drawing_alt(k);
                                    p.push(&OBJECT_CHAR.to_string(), &pa, field);
                                }
                            }
                            "w:pict" | "w:object" => {
                                if let Some(o) = vml.flatten() {
                                    let mut pa = a.clone();
                                    pa.object = Some(o);
                                    pa.alt = k.find("v:shape").or_else(|| k.find("v:image")).and_then(|e| e.attr("alt")).map(clean_alt).filter(|s| !s.is_empty()).map(|s| Arc::from(s.as_str()));
                                    p.push(&OBJECT_CHAR.to_string(), &pa, field);
                                }
                            }
                            // Ruby inside a run (Word writes it there too): the base text.
                            "w:ruby" => {
                                if let Some(b) = k.child("w:rubyBase") {
                                    self.runs(b, p, link, field);
                                }
                            }
                            "w:footnoteReference" | "w:endnoteReference" => {
                                let kind = if k.name == "w:footnoteReference" { NoteKind::Foot } else { NoteKind::End };
                                let id = k.attr("w:id").unwrap_or("").to_string();
                                let known = if kind == NoteKind::Foot { self.foot_xml.contains_key(&id) } else { self.end_xml.contains_key(&id) };
                                if !known || self.in_note || field.in_margin {
                                    self.rep.note(Kind::Dropped, "footnotes and endnotes in notes, headers and footers");
                                } else if let Some(nid) = self.doc.notes.add(Note { kind, paras: Vec::new() }) {
                                    let pos = p.text.len() as u32;
                                    for (name, off, _) in &self.open_marks {
                                        if *off == pos {
                                            self.note_marks.entry(name.clone()).or_insert(nid);
                                        }
                                    }
                                    let mut na = a.clone();
                                    na.vert = None;
                                    na.style = None;
                                    na.object = None;
                                    na.note = Some(nid);
                                    p.push(&OBJECT_CHAR.to_string(), &na, field);
                                    self.pending.push((nid, kind, id));
                                }
                            }
                            "w:commentReference" if !field.in_margin => {
                                if let Some(wid) = k.attr("w:id") {
                                    self.point_comment(wid, p);
                                }
                            }
                            "w:rPr" | "w:lastRenderedPageBreak" | "w:delText" => {}
                            _ => {}
                        }
                    }
                }
                "w:hyperlink" => {
                    let target = x.attr("r:id").and_then(|id| self.rels.get(id)).filter(|r| r.2).map(|r| Arc::from(&r.1[..r.1.floor_char_boundary(8192)]));
                    let anchor = x.attr("w:anchor").map(|a| Arc::from(format!("#{}", &a[..a.floor_char_boundary(1024)]).as_str()));
                    let l = target.or(anchor);
                    self.runs(x, p, l.as_ref().or(link), field);
                }
                "w:fldSimple" => {
                    let instr = x.attr("w:instr").unwrap_or("");
                    if let Some(xe) = xe_field(instr).filter(|_| field.live_sequences() && field.shows_result()) {
                        let mut xa = CharAttrs::default();
                        xa.index_entry = Some(xe);
                        p.push(&OBJECT_CHAR.to_string(), &xa, field);
                        continue;
                    }
                    if let Some(tag) = citation_field(instr).filter(|_| field.live_sequences() && field.shows_result()) {
                        let mut a = x.find("w:r").map(|r| self.run_attrs(r, link, field)).unwrap_or_default();
                        a.object = None;
                        a.note = None;
                        let shown: String = x.children("w:r").flat_map(|r| r.children("w:t")).map(|t| t.text()).collect();
                        self.push_citation(p, &a, tag, &shown, field);
                        continue;
                    }
                    if let Some(kind) = sequence_field(instr).filter(|_| field.live_sequences() && field.shows_result()) {
                        let mut a = x.find("w:r").map(|r| self.run_attrs(r, link, field)).unwrap_or_default();
                        a.sequence = Some(kind);
                        p.push(&OBJECT_CHAR.to_string(), &a, field);
                        continue;
                    }
                    if let Some(kind) = figure_index(instr).filter(|_| field.live_sequences() && field.shows_result()) {
                        let mut index = FieldState { stack: vec![Frame { stage: Stage::Result, figure_list: Some(kind), ..Default::default() }], ..Default::default() };
                        self.runs(x, p, link, &mut index);
                        continue;
                    }
                    if let Some(mf) = merge_field(instr).filter(|_| !self.in_shape) {
                        let mut a = x.find("w:r").map(|r| self.run_attrs(r, link, field)).unwrap_or_default();
                        a.object = None;
                        a.note = None;
                        a.field = None;
                        a.sequence = None;
                        a.index_entry = None;
                        a.equation = None;
                        a.merge_field = Some(Arc::from(mf.as_str()));
                        p.push(&OBJECT_CHAR.to_string(), &a, field);
                        continue;
                    }
                    match page_field(instr) {
                        Some(s) if field.in_margin => {
                            let a = x.find("w:rPr").map(|r| rpr(r, &mut self.rep)).unwrap_or_default();
                            p.push(s, &a, field);
                        }
                        _ if field.live_ref(instr) && field.shows_result() => {
                            let mut a = x.find("w:rPr").map(|r| rpr(r, &mut self.rep)).unwrap_or_default();
                            if let Some(l) = link {
                                a.link = Some(l.clone());
                            }
                            let shown: String = x.children("w:r").flat_map(|r| r.children("w:t")).map(|t| t.text()).collect();
                            self.push_ref(p, &a, instr, &shown, field);
                        }
                        _ => self.runs(x, p, link, field),
                    }
                }
                "w:bookmarkStart" if !self.in_note && !field.in_margin => {
                    if let Some(n) = x.attr("w:name").filter(|n| !n.is_empty() && n.len() <= 256 && *n != "_GoBack") {
                        if self.open_marks.len() < 64 {
                            self.open_marks.push((n.to_string(), p.text.len() as u32, true));
                        }
                    }
                }
                "w:ruby" => {
                    if let Some(b) = x.child("w:rubyBase") {
                        self.runs(b, p, link, field);
                    }
                }
                "w:ins" | "w:moveTo" => {
                    let was = self.ins;
                    self.ins = self.rev_of(x).or(was);
                    self.runs(x, p, link, field);
                    self.ins = was;
                }
                "w:del" | "w:moveFrom" => {
                    // Read inline, made a tombstone once the text is read.
                    if let Some(rev) = self.rev_of(x) {
                        let was = p.del;
                        p.del = Some(rev);
                        self.runs(x, p, link, field);
                        p.del = was;
                    }
                }
                "w:smartTag" | "w:customXml" | "w:sdt" | "w:sdtContent" | "w:dir" | "w:bdo" => {
                    let inner = if x.name == "w:sdt" { x.child("w:sdtContent") } else { Some(x) };
                    if let Some(i) = inner {
                        self.runs(i, p, link, field);
                    }
                }
                "m:oMath" => match crate::math::read_omml(x, false) {
                    Ok(eq) => {
                        let mut ea = CharAttrs { equation: Some(Arc::new(eq)), ..Default::default() };
                        if let Some(l) = link {
                            ea.link = Some(l.clone());
                        }
                        p.push(&OBJECT_CHAR.to_string(), &ea, field);
                    }
                    Err(_) => self.rep.note(Kind::Dropped, "equations"),
                },
                "m:oMathPara" => {
                    let mut any = false;
                    for om in x.els().filter(|e| e.name == "m:oMath" || e.name == "oMath") {
                        any = true;
                        match crate::math::read_omml(om, true) {
                            Ok(eq) => {
                                let mut ea = CharAttrs { equation: Some(Arc::new(eq)), ..Default::default() };
                                if let Some(l) = link {
                                    ea.link = Some(l.clone());
                                }
                                p.push(&OBJECT_CHAR.to_string(), &ea, field);
                            }
                            Err(_) => self.rep.note(Kind::Dropped, "equations"),
                        }
                    }
                    if !any {
                        self.rep.note(Kind::Dropped, "equations");
                    }
                }
                "w:commentRangeStart" | "w:commentRangeEnd" => self.comment_mark(x),
                _ => {}
            }
        }
    }

    /// Our revision for a tracked change's author (one per author, dated by
    /// their first change read).
    fn rev_of(&mut self, x: &El) -> Option<RevId> {
        let author: String = x.attr("w:author").unwrap_or("Unknown").chars().take(256).collect();
        if let Some(&r) = self.revs.get(&author) {
            return Some(r);
        }
        let date: String = x.attr("w:date").unwrap_or("").chars().take(64).collect();
        let set = self.revs.len() as u32;
        let r = self.doc.revisions.add(Revision { author: author.as_str().into(), date: date.into(), set, name: "".into() })?;
        self.revs.insert(author, r);
        Some(r)
    }

    /// A comment range's start or end: the comment joins or leaves the set
    /// over the text. Replies get no range of their own.
    fn comment_mark(&mut self, x: &El) {
        if self.in_note {
            return;
        }
        let Some(wid) = x.attr("w:id") else { return };
        if x.name == "w:commentRangeEnd" {
            if let Some(&id) = self.comment_ids.get(wid) {
                self.active.retain(|&a| a != id);
            }
            return;
        }
        let Some(id) = self.comment_id(wid) else { return };
        if let Err(i) = self.active.binary_search(&id) {
            self.active.insert(i, id);
        }
    }

    /// Our comment for `w:id` `wid` (made the first time); none for a reply.
    fn comment_id(&mut self, wid: &str) -> Option<CommentId> {
        if self.comment_parent.get(wid).is_some_and(|p| self.comment_xml.contains_key(p)) {
            return None;
        }
        if let Some(&id) = self.comment_ids.get(wid) {
            return Some(id);
        }
        let c = self.comment_xml.get(wid)?;
        let cut = |s: Option<&str>, n: usize| -> Arc<str> { Arc::from(s.unwrap_or("").chars().take(n).collect::<String>().as_str()) };
        let comment = Comment { author: cut(c.attr("w:author"), 256), initials: cut(c.attr("w:initials"), 16), date: cut(c.attr("w:date"), 64), text: comment_text(c), parent: None, done: self.comment_done.get(wid).copied().unwrap_or(false) };
        let id = self.doc.comments.add(comment)?;
        self.comment_ids.insert(wid.to_string(), id);
        Some(id)
    }

    /// A comment with a reference and no range: over the character before it.
    fn point_comment(&mut self, wid: &str, p: &mut Para) {
        if self.in_note || self.comment_ids.contains_key(wid) {
            return;
        }
        let Some((at, _)) = p.text.char_indices().next_back() else { return };
        let Some(id) = self.comment_id(wid) else { return };
        let at = at as u32;
        let i = p.runs.iter().rposition(|r| r.0 <= at).unwrap_or(0);
        if p.runs[i].0 < at {
            let a = p.runs[i].1.clone();
            p.runs.insert(i + 1, (at, a));
        }
        let last = p.runs.len() - 1;
        let a = &mut p.runs[last].1;
        let mut ids: Vec<CommentId> = a.comments.as_deref().unwrap_or(&[]).to_vec();
        if let Err(k) = ids.binary_search(&id) {
            ids.insert(k, id);
        }
        a.comments = Some(ids.into());
    }

    /// Replies to the comments read, after the text: in comments.xml's order,
    /// so a reply follows what it answers.
    fn read_replies(&mut self, order: &[String]) {
        for wid in order {
            if self.comment_ids.contains_key(wid) {
                continue;
            }
            let Some(parent) = self.comment_parent.get(wid).and_then(|p| self.comment_ids.get(p)).copied() else {
                if self.comment_xml.contains_key(wid) {
                    self.rep.note(Kind::Dropped, "comments without a range in the text");
                }
                continue;
            };
            let Some(c) = self.comment_xml.get(wid) else { continue };
            let cut = |s: Option<&str>, n: usize| -> Arc<str> { Arc::from(s.unwrap_or("").chars().take(n).collect::<String>().as_str()) };
            let comment = Comment { author: cut(c.attr("w:author"), 256), initials: cut(c.attr("w:initials"), 16), date: cut(c.attr("w:date"), 64), text: comment_text(c), parent: Some(parent), done: self.comment_done.get(wid).copied().unwrap_or(false) };
            if let Some(id) = self.doc.comments.add(comment) {
                self.comment_ids.insert(wid.clone(), id);
            }
        }
    }

    fn push_citation(&mut self, p: &mut Para, a: &CharAttrs, tag: &str, shown: &str, field: &FieldState) {
        if let Some(&sid) = self.source_tags.get(tag) {
            let mut ca = a.clone();
            ca.field = Some(Field::Citation(sid));
            ca.object = None;
            ca.note = None;
            ca.index_entry = None;
            if !shown.trim().is_empty() {
                self.doc.field_values.entry(Field::Citation(sid)).or_insert_with(|| {
                    shown.trim().chars().take(officina_text::model::MAX_REF_TEXT).collect::<String>().into()
                });
            }
            p.push(&OBJECT_CHAR.to_string(), &ca, field);
        } else if !shown.is_empty() {
            p.push(shown, a, field);
        }
    }

    /// A reference field read: a U+FFFC whose field names its bookmark (bound
    /// once the document is read); `shown` is what the file showed.
    fn push_ref(&mut self, p: &mut Para, a: &CharAttrs, instr: &str, shown: &str, field: &FieldState) {
        let Some((kind, name)) = ref_field(instr) else { return };
        let k = match self.ref_index.get(name) {
            Some(&k) => k,
            None if self.ref_names.len() < 1 << 20 => {
                let k = self.ref_names.len() as u64;
                self.ref_names.push(name.to_string());
                self.ref_index.insert(name.to_string(), k);
                k
            }
            None => return,
        };
        let f = match kind {
            RefKind::Page => Field::PageRef(fields::UNBOUND | k),
            RefKind::Text => Field::TextRef(fields::UNBOUND | k),
            RefKind::Num => Field::NumRef(fields::UNBOUND | k),
            RefKind::Note => Field::NoteRef(fields::UNBOUND_NOTE | (k as NoteId)),
        };
        self.ref_shown.entry(f).or_insert_with(|| shown.to_string());
        let mut fa = a.clone();
        fa.field = Some(f);
        fa.object = None;
        fa.note = None;
        p.push(&OBJECT_CHAR.to_string(), &fa, field);
    }

    /// The framed paragraphs read (the last blocks) taken out into a text
    /// box floating as their frame says; `None` (and the paragraphs left
    /// in line) when there are none or they carry what a move would break.
    fn close_frame(&mut self) -> Option<ObjectRef> {
        use officina_text::model::{Geom, ShapeData, MAX_SHAPES, MAX_SHAPE_PARAS};
        let (start, f) = self.frame.take()?;
        let end = self.doc.blocks.len();
        let blocked = start >= end
            || end - start > MAX_SHAPE_PARAS
            || self.doc.shapes.next_id() as usize >= MAX_SHAPES
            || self.dels.iter().any(|d| d.0 .0 >= start)
            || self.del_marks.iter().any(|d| d.0 >= start)
            || self.drop.as_ref().is_some_and(|d| d.0 >= start)
            || self.sec_from > start
            || self.secs.iter().any(|x| x.0.is_some_and(|b| b >= start))
            || (start..end).any(|k| self.doc.para(k).is_none_or(|p| p.props.section.is_some() || p.props.cell.is_some()));
        if blocked {
            self.rep.note(Kind::Approximate, "frames (kept in line)");
            return None;
        }
        let mut paras = Vec::new();
        while self.doc.blocks.len() > start {
            if let Some(Block::Para(p)) = self.doc.blocks.remove(start) {
                paras.push(p);
            }
        }
        // Its size: the frame's, or as wide as the text and as tall as
        // its lines (a guess the layout doesn't correct).
        let g = &self.doc.page;
        let text_w = (g.width - g.margin_start - g.margin_end).max(1440);
        let w = twips(f.attr("w:w")).filter(|w| *w > 0).unwrap_or(text_w).clamp(144, MAX_OBJECT_TWIPS as i32);
        let lines: i32 = paras.iter().map(|p| (p.text.chars().count() as i32 * 110 / w.max(1) + 1).min(200)).sum();
        let h = match twips(f.attr("w:h")) {
            Some(h) if h > 0 => h,
            _ => lines * 276,
        }
        .clamp(144, MAX_OBJECT_TWIPS as i32);
        let mut sd = ShapeData::new(Geom::preset("rect"));
        sd.inset = [0; 4];
        sd.paras = paras;
        let id = self.doc.shapes.add(sd)?;
        let rel = |v: Option<&str>| match v {
            Some("page") => Rel::Page,
            Some("margin") => Rel::Margin,
            _ => Rel::Text,
        };
        let gap = [twips(f.attr("w:hSpace")), twips(f.attr("w:vSpace"))].into_iter().flatten().max().unwrap_or(0).clamp(0, 2880);
        let wrap = match f.attr("w:wrap") {
            Some("notBeside") => Wrap::TopBottom,
            Some("none") => Wrap::InFront,
            _ => Wrap::Square,
        };
        let mut fl = Float { wrap, gap, h_rel: rel(f.attr("w:hAnchor").or(Some("text"))), v_rel: rel(f.attr("w:vAnchor").or(Some("margin"))), ..Float::default() };
        fl.h_align = match f.attr("w:xAlign") {
            Some("left" | "inside") => HAlign::Start,
            Some("center") => HAlign::Center,
            Some("right" | "outside") => HAlign::End,
            _ => {
                fl.x = twips(f.attr("w:x")).unwrap_or(0).clamp(-MAX_FLOAT_OFFSET, MAX_FLOAT_OFFSET);
                HAlign::Offset
            }
        };
        let area = if fl.v_rel == Rel::Page { g.height } else { g.height - g.margin_top - g.margin_bottom };
        fl.y = match f.attr("w:yAlign") {
            Some("top" | "inside") => 0,
            Some("center") => ((area - h) / 2).max(0),
            Some("bottom" | "outside") => (area - h).max(0),
            _ => twips(f.attr("w:y")).unwrap_or(0).clamp(-MAX_FLOAT_OFFSET, MAX_FLOAT_OFFSET),
        };
        // Without a place down, Word puts it where its paragraph was.
        if f.attr("w:y").is_none() && f.attr("w:yAlign").is_none() {
            fl.v_rel = Rel::Text;
            fl.y = 0;
        }
        Some(ObjectRef { image: id, width: w as u32, height: h as u32, float: Some(fl), shape: true })
    }

    /// One `w:p` into the document; returns its block.
    fn para(&mut self, e: &El, cell: Option<CellRef>, field: &mut FieldState) -> usize {
        let pp = e.child("w:pPr");
        // A frame: framed paragraphs in a row with the same frame are one
        // text box; the paragraph after them anchors it.
        let framed = pp.and_then(|p| p.child("w:framePr")).filter(|f| f.attr("w:dropCap").is_none_or(|d| d == "none"));
        let can_frame = cell.is_none() && !self.in_note && !field.in_margin && !self.in_shape && self.box_depth == 0;
        if framed.is_some() && !can_frame {
            self.rep.note(Kind::Approximate, "frames (kept in line)");
        }
        let framed = framed.filter(|_| can_frame);
        let same_frame = matches!((&self.frame, framed), (Some((_, a)), Some(b)) if a.attrs == b.attrs);
        let anchored = if self.frame.is_some() && !same_frame { self.close_frame() } else { None };
        let mut props = pp.map(|p| ppr(p, &mut self.rep)).unwrap_or_default();
        let style = pp.and_then(|p| p.child("w:pStyle")).and_then(val).and_then(|s| self.styles.get(s).copied()).filter(|&s| self.doc.styles.styles[s as usize].kind == StyleKind::Para).unwrap_or(0);
        if let Some(n) = pp.and_then(|p| p.child("w:numPr")) {
            props.list = self.numbering.list(n);
        }
        props.cell = cell;
        if cell.is_some() {
            props.space_after = props.space_after.or(Some(0));
        }
        let tracked = !self.in_shape;
        if tracked {
            // Only a break inside one cell (or outside tables) is ours to mark.
            let same = |a: Option<CellRef>, b: Option<CellRef>| match (a, b) {
                (None, None) => true,
                (Some(x), Some(y)) => (x.table, x.row, x.col) == (y.table, y.row, y.col),
                _ => false,
            };
            props.rev = self.break_rev.take().filter(|b| same(b.1, cell)).map(|b| b.0);
        }
        if let Some(ch) = pp.and_then(|p| p.child("w:pPrChange")) {
            if let Some(rev) = self.rev_of(ch) {
                let old_pp = ch.child("w:pPr");
                let old_style = old_pp.and_then(|p| p.child("w:pStyle")).and_then(val).and_then(|s| self.styles.get(s).copied()).filter(|&s| self.doc.styles.styles[s as usize].kind == StyleKind::Para).unwrap_or(0);
                let mut old_props = old_pp.map(|p| ppr(p, &mut self.rep)).unwrap_or_default();
                old_props.fmt = None;
                old_props.rev = None;
                props.fmt = Some(Arc::new(ParaFmtChange { rev, style: old_style, props: Box::new(old_props) }));
            }
        }
        let mark_rpr = pp.and_then(|p| p.child("w:rPr"));
        let mut p = Para::default();
        // The paragraph mark's formatting is its typing format when it is empty.
        let mark = pp.and_then(|p| p.child("w:rPr")).map(|r| rpr(r, &mut self.rep)).unwrap_or_default();
        field.in_note = self.in_note;
        field.in_shape = self.in_shape;
        self.runs(e, &mut p, None, field);
        if p.figure_list.is_some() && cell.is_none() && !field.in_note && !field.in_margin {
            props.figure_list = p.figure_list;
        } else if p.has_index_result && cell.is_none() && !self.in_note && !field.in_margin {
            let sname = self.doc.styles.styles[style as usize].name.to_ascii_lowercase();
            let first_bold = p.runs.first().is_some_and(|r| r.1.bold == Some(true));
            let trimmed = p.text.trim();
            let has_field = p.runs.iter().any(|r| r.1.field.is_some());
            let level = if sname.contains("indexheading") || (!has_field && !p.text.contains('\t') && first_bold && trimmed.chars().count() <= 2) {
                0
            } else if sname.ends_with("index2") || sname.ends_with("index 2") || props.indent_start.unwrap_or(0) >= 240 {
                2
            } else {
                1
            };
            props.index_list = Some(level);
        } else if p.has_bib_result && cell.is_none() && !self.in_note && !field.in_margin {
            props.bib_list = true;
        } else if p.has_toc_result && cell.is_none() && !self.in_note && !field.in_margin {
            let name = self.doc.styles.styles[style as usize].name.to_ascii_lowercase();
            let level = name.strip_prefix("toc").or_else(|| name.strip_prefix("contents")).and_then(|n| n.trim().parse::<u8>().ok()).filter(|l| (1..=9).contains(l)).unwrap_or(1);
            props.toc = Some(level);
        }
        let mut runs: Vec<(u32, u32)> = p.runs.into_iter().map(|(at, a)| (at, self.doc.attrs.intern(a))).collect();
        if runs.is_empty() {
            runs.push((0, self.doc.attrs.intern(mark)));
        }
        // Tab stops add to the style's (Word's rule); ours replace them.
        if let Some(t) = pp.and_then(|p| p.child("w:tabs")) {
            let (mine, clears) = tab_stops(t);
            let mut all: Vec<TabStop> = self.doc.styles.para_format(style, &ParaProps::default()).0.tabs.into_iter().filter(|s| !clears.contains(&s.pos) && !mine.iter().any(|m| m.pos == s.pos)).collect();
            all.extend(mine);
            all.sort_by_key(|s| s.pos);
            all.truncate(MAX_TABS);
            props.tabs = Some(all);
        }
        // Word's dropped capital is a paragraph of its own (a frame holding
        // the letter) before the one it drops into: its text and runs go to
        // the front of that one, which takes the drop.
        let mut text = p.text.clone();
        let mut runs = runs;
        let mut props = props;
        let dropped = matches!(props.drop_cap, Some(Some(_))) && cell.is_none() && !text.is_empty() && !text.contains(OBJECT_CHAR);
        if let Some((at, dc, dtext, druns)) = self.drop.take() {
            if at + 1 == self.doc.blocks.len() && !dropped {
                self.doc.blocks.remove(at);
                let n = dtext.len() as u32;
                // The letter's size was the frame's: the drop sizes it now.
                let body = runs.first().map(|r| self.doc.attrs.get(r.1).size).unwrap_or(None);
                let druns: Vec<(u32, u32)> = druns.into_iter().map(|(s, a)| (s, self.doc.attrs.intern(CharAttrs { size: body, ..self.doc.attrs.get(a).clone() }))).collect();
                runs = druns.into_iter().chain(runs.into_iter().map(|(s, a)| (s + n, a))).collect();
                runs.dedup_by(|b, a| a.1 == b.1);
                text = format!("{dtext}{text}");
                props.drop_cap = Some(Some(dc));
            }
        }
        if dropped {
            if let Some(Some(dc)) = props.drop_cap.take() {
                self.drop = Some((self.doc.blocks.len(), dc, text.clone(), runs.clone()));
            }
        }
        // The frame before it floats from its start.
        if let Some(o) = anchored {
            let base = runs.first().map(|r| self.doc.attrs.get(r.1).clone()).unwrap_or_default();
            let a = self.doc.attrs.intern(CharAttrs { object: Some(o), link: None, field: None, note: None, ..base });
            let n = OBJECT_CHAR.len_utf8() as u32;
            runs = std::iter::once((0, a)).chain(runs.into_iter().map(|(s, a)| (s + n, a))).collect();
            text.insert(0, OBJECT_CHAR);
        }
        let k = self.doc.push_para(&text, style, runs);
        self.doc.blocks.update(k, |b| {
            if let Some(q) = b.as_para_mut() {
                q.props = props;
            }
        });
        if let Some(f) = framed {
            if self.frame.is_none() {
                self.frame = Some((k, f.clone()));
            }
        }
        if !self.open_marks.is_empty() && !self.in_note && !field.in_margin {
            let id = self.doc.para(k).map_or(0, |q| q.id);
            let extra = if anchored.is_some() { OBJECT_CHAR.len_utf8() as u32 } else { 0 };
            for (n, off, user) in std::mem::take(&mut self.open_marks) {
                self.marks.entry(n.clone()).or_insert(id);
                if user && is_user_bookmark(&n) && self.doc.bookmarks.len() < MAX_BOOKMARKS {
                    self.doc.bookmarks.entry(Arc::from(n.as_str())).or_insert(Bookmark { block: id, offset: off.saturating_add(extra) });
                }
            }
        }
        if tracked {
            if let Some(sdels) = &mut self.sub_dels {
                let local = k.saturating_sub(self.sub_base);
                sdels.extend(p.dels.iter().map(|&(s, e, r)| ((local, s), (local, e), r)));
                if let Some(m) = mark_rpr {
                    if let Some(x) = m.child("w:ins").or_else(|| m.child("w:moveTo")) {
                        self.break_rev = self.rev_of(x).map(|r| (r, cell));
                    }
                    if let Some(x) = m.child("w:del").or_else(|| m.child("w:moveFrom")) {
                        if let Some(r) = self.rev_of(x) {
                            self.sub_del_marks.push((local, r));
                        }
                    }
                }
            } else {
                self.dels.extend(p.dels.iter().map(|&(s, e, r)| ((k, s), (k, e), r)));
                // The paragraph mark inserted: the break after it; deleted: it
                // joins the next paragraph.
                if let Some(m) = mark_rpr {
                    if let Some(x) = m.child("w:ins").or_else(|| m.child("w:moveTo")) {
                        self.break_rev = self.rev_of(x).map(|r| (r, cell));
                    }
                    if let Some(x) = m.child("w:del").or_else(|| m.child("w:moveFrom")) {
                        if let Some(r) = self.rev_of(x) {
                            self.del_marks.push((k, r));
                        }
                    }
                }
            }
        }
        // Text boxes anchored in it: their paragraphs after it.
        let boxes = std::mem::take(&mut self.boxes);
        if !boxes.is_empty() {
            self.box_depth += 1;
            for b in &boxes {
                match cell {
                    Some(c) => self.cell_content(b, c, 1, field),
                    None => self.box_blocks(b, field, 0),
                }
            }
            self.box_depth -= 1;
        }
        k
    }

    /// The text of each note anchored in the text: read as blocks at the end of
    /// the document, then taken out into the note.
    fn read_notes(&mut self) {
        let pending = std::mem::take(&mut self.pending);
        if pending.is_empty() {
            return;
        }
        self.in_note = true;
        let main_rels = std::mem::take(&mut self.rels);
        for (nid, kind, id) in pending {
            let el = if kind == NoteKind::Foot { self.foot_xml.get(&id) } else { self.end_xml.get(&id) }.cloned();
            self.rels = if kind == NoteKind::Foot { self.foot_rels.clone() } else { self.end_rels.clone() };
            let before = self.doc.blocks.len();
            self.sub_dels = Some(Vec::new());
            self.sub_del_marks.clear();
            self.sub_base = before;
            self.break_rev = None;
            if let Some(el) = el {
                let mut field = FieldState::default();
                self.box_blocks(&el, &mut field, 0);
            }
            let mut sub_dels = self.sub_dels.take().unwrap_or_default();
            let sub_del_marks = std::mem::take(&mut self.sub_del_marks);
            self.break_rev = None;
            let mut paras = Vec::new();
            while self.doc.blocks.len() > before {
                if let Some(Block::Para(mut p)) = self.doc.blocks.remove(before) {
                    p.props.cell = None;
                    paras.push(p);
                }
            }
            // The space Word puts after the number.
            let mut trimmed_first = false;
            if let Some(p) = paras.first_mut() {
                if p.text.starts_with(' ') {
                    p.text.remove(0);
                    for r in p.runs.iter_mut().skip(1) {
                        r.0 = r.0.saturating_sub(1);
                    }
                    p.normalize();
                    trimmed_first = true;
                }
            }
            if trimmed_first {
                for (a, b, _) in &mut sub_dels {
                    if a.0 == 0 {
                        a.1 = a.1.saturating_sub(1);
                    }
                    if b.0 == 0 {
                        b.1 = b.1.saturating_sub(1);
                    }
                }
            }
            for (k, rev) in sub_del_marks {
                if k + 1 < paras.len() {
                    let end = paras[k].text.len() as u32;
                    sub_dels.push(((k, end), (k + 1, 0), rev));
                }
            }
            self.doc.make_para_deletions(&mut paras, sub_dels);
            if paras.len() > MAX_NOTE_PARAS {
                paras.truncate(MAX_NOTE_PARAS);
            }
            if paras.is_empty() {
                let id = self.doc.new_id();
                paras.push(officina_text::model::Para::new(id, "", 0));
            }
            self.doc.notes.set(nid, Some(Note { kind, paras }));
        }
        self.rels = main_rels;
        self.in_note = false;
        self.doc.notes.renumber();
    }

    /// The header's and footer's own paragraphs: formatted, pictures in
    /// line, page fields as `{page}` and `{pages}`.
    fn read_margins(&mut self) {
        self.in_note = true;
        let main_rels = std::mem::take(&mut self.rels);
        for (kind, header, target) in std::mem::take(&mut self.margin_parts) {
            let Some(e) = part(self.archive, &target).ok().flatten() else { continue };
            self.rels = rels(self.archive, &target).unwrap_or_default();
            let before = self.doc.blocks.len();
            self.sub_dels = Some(Vec::new());
            self.sub_del_marks.clear();
            self.sub_base = before;
            self.break_rev = None;
            let mut field = FieldState { in_margin: true, ..Default::default() };
            self.box_blocks(&e, &mut field, 0);
            let mut sub_dels = self.sub_dels.take().unwrap_or_default();
            let sub_del_marks = std::mem::take(&mut self.sub_del_marks);
            self.break_rev = None;
            let mut paras = Vec::new();
            while self.doc.blocks.len() > before {
                if let Some(Block::Para(mut p)) = self.doc.blocks.remove(before) {
                    p.props.section = None;
                    p.props.list = None;
                    paras.push(p);
                }
            }
            for (k, rev) in sub_del_marks {
                if k + 1 < paras.len() && paras[k].props.cell.is_none() && paras[k + 1].props.cell.is_none() {
                    let end = paras[k].text.len() as u32;
                    sub_dels.push(((k, end), (k + 1, 0), rev));
                }
            }
            let has_cells = paras.iter().any(|p| p.props.cell.is_some());
            if !has_cells {
                self.doc.make_para_deletions(&mut paras, sub_dels);
            }
            let mut paras = officina_text::model::rows_as_lines(paras);
            // Trailing empty paragraphs take room for nothing.
            while paras.len() > 1 && paras.last().is_some_and(|p| p.text.is_empty()) {
                paras.pop();
            }
            if paras.len() > MAX_MARGIN_PARAS {
                self.rep.note(Kind::Approximate, "very long headers and footers (cut)");
                paras.truncate(MAX_MARGIN_PARAS);
            }
            if let Some(h) = self.margin_slot(kind, header) {
                h.paras = paras;
            }
        }
        self.rels = main_rels;
        self.in_note = false;
    }

    /// A text box's paragraphs and tables, through content controls and the like.
    fn box_blocks(&mut self, b: &El, field: &mut FieldState, depth: usize) {
        for x in b.els() {
            match x.name.as_str() {
                // A paragraph that only holds the watermark takes no line.
                "w:p" if field.in_margin && x.find("w:t").is_none() && {
                    let mut v = Vec::new();
                    all_of(x, "w:pict", &mut v, 0);
                    !v.is_empty() && v.iter().all(|p| p.els().any(is_watermark))
                } => {}
                "w:p" => {
                    self.para(x, None, field);
                }
                "w:tbl" => self.table(x, 0, field),
                "w:sdt" if depth < 16 => {
                    if let Some(c) = x.child("w:sdtContent") {
                        self.box_blocks(c, field, depth + 1);
                    }
                }
                "w:customXml" | "w:ins" | "w:moveTo" if depth < 16 => self.box_blocks(x, field, depth + 1),
                _ => {}
            }
        }
    }

    fn table(&mut self, t: &El, depth: usize, field: &mut FieldState) {
        let grid: Vec<u32> = t.child("w:tblGrid").map(|g| g.children("w:gridCol").map(|c| num(c.attr("w:w")).unwrap_or(1440).clamp(1, MAX_OBJECT_TWIPS as i64) as u32).collect()).unwrap_or_default();
        let table = self.next_table;
        self.next_table += 1;
        let tbl = t.child("w:tblPr");
        let look = self.table_look_of(tbl);
        let mut rows = Vec::new();
        wrapped(t, "w:tr", &mut rows, 0);
        // Only the rows at the top repeat as headers (Word ignores the
        // mark on a row after one without it).
        let mut leading = true;
        for (r, tr) in rows.into_iter().enumerate() {
            let mut col = 0usize;
            let mut cells = Vec::new();
            wrapped(tr, "w:tc", &mut cells, 0);
            let trpr = tr.child("w:trPr");
            let row_look = RowLook {
                header: leading && trpr.and_then(|p| p.child("w:tblHeader")).is_some_and(on),
                cant_split: trpr.and_then(|p| p.child("w:cantSplit")).is_some_and(on),
                height: trpr.and_then(|p| p.child("w:trHeight")).and_then(|h| num(val(h))).map_or(0, |v| v.clamp(0, u16::MAX as i64) as u16),
                exact: trpr.and_then(|p| p.child("w:trHeight")).and_then(|h| h.attr("w:hRule")) == Some("exact"),
            };
            leading = row_look.header;
            for (c, tc) in cells.into_iter().enumerate() {
                let pr = tc.child("w:tcPr");
                let span = pr.and_then(|p| p.child("w:gridSpan")).and_then(|g| num(val(g))).unwrap_or(1).clamp(1, 63) as usize;
                let merged_up = pr.and_then(|p| p.child("w:vMerge")).is_some_and(|v| val(v).is_none_or(|x| x == "continue"));
                let width = (col..col + span).map(|g| grid.get(g).copied().unwrap_or(0)).sum::<u32>();
                let width = if width == 0 { pr.and_then(|p| p.child("w:tcW")).filter(|w| w.attr("w:type") == Some("dxa")).and_then(|w| num(w.attr("w:w"))).unwrap_or(2000).clamp(1, MAX_OBJECT_TWIPS as i64) as u32 } else { width.min(MAX_OBJECT_TWIPS) };
                col += span;
                let mut cell = CellRef { table, row: r as u32, col: c.min(u16::MAX as usize) as u16, width, row_look, merged_up, span: span as u8, ..Default::default() };
                if let Some(pr) = pr {
                    if let Some(b) = pr.child("w:tcBorders") {
                        cell.look.borders = cell_borders(b);
                    }
                    if let Some(sh) = pr.child("w:shd") {
                        cell.look.shading = Some(shading(sh));
                    }
                    cell.look.valign = match pr.child("w:vAlign").and_then(val) {
                        Some("center") => VAlign::Center,
                        Some("bottom") => VAlign::Bottom,
                        _ => VAlign::Top,
                    };
                    if let Some(m) = pr.child("w:tcMar") {
                        cell.look.pad = Some(cell_margins(m, look.pad.unwrap_or(WORD_PAD)));
                    }
                }
                let before = self.doc.blocks.len();
                self.cell_content(tc, cell, depth, field);
                if self.doc.blocks.len() == before {
                    let k = self.doc.push_para("", 0, vec![]);
                    self.doc.blocks.update(k, |b| {
                        if let Some(q) = b.as_para_mut() {
                            q.props.cell = Some(cell);
                            q.props.space_after = Some(0);
                        }
                    });
                }
            }
        }
    }

    /// A table's own look from its `w:tblPr`: its style (or Word's plain
    /// table, with no rules, when it names none the file has), borders,
    /// shading, cell margins, place and parts.
    fn table_look_of(&mut self, tbl: Option<&El>) -> TableLook {
        let mut look = TableLook { pad: Some(WORD_PAD), ..TableLook::default() };
        let Some(p) = tbl else {
            look.borders = Some(TableBorders::default());
            self.doc.tables.insert(self.next_table - 1, look.clone());
            return look;
        };
        look.style = p.child("w:tblStyle").and_then(val).and_then(|id| self.table_styles.get(id).cloned());
        let style = look.style.as_ref().and_then(|n| self.doc.styles.tables.get(n));
        look.borders = match p.child("w:tblBorders") {
            Some(b) => {
                // Over the style's sides: a side the table names (even as
                // nil) is its own.
                let base = style.map(|s| s.borders).unwrap_or_default();
                let side = |a: &str, alt: &str, under: Option<Border>| match b.child(a).or_else(|| b.child(alt)) {
                    Some(x) => border(x),
                    None => under,
                };
                Some(TableBorders { top: side("w:top", "w:top", base.top), bottom: side("w:bottom", "w:bottom", base.bottom), start: side("w:start", "w:left", base.start), end: side("w:end", "w:right", base.end), inside_h: side("w:insideH", "w:insideH", base.inside_h), inside_v: side("w:insideV", "w:insideV", base.inside_v) })
            }
            None if style.is_none() => Some(TableBorders::default()),
            None => None,
        };
        look.shading = p.child("w:shd").and_then(shading);
        if let Some(m) = p.child("w:tblCellMar") {
            look.pad = Some(cell_margins(m, WORD_PAD));
        }
        look.align = match p.child("w:jc").and_then(val) {
            Some("center") => TableAlign::Center,
            Some("right") | Some("end") => TableAlign::End,
            _ => TableAlign::Start,
        };
        look.indent = p.child("w:tblInd").filter(|x| x.attr("w:type").is_none_or(|t| t == "dxa")).and_then(|x| num(x.attr("w:w"))).map_or(0, |v| v.clamp(-31_680, 31_680) as i32);
        look.autofit = p.child("w:tblLayout").and_then(|x| x.attr("w:type")) != Some("fixed");
        if let Some(l) = p.child("w:tblLook") {
            look.look = table_look(l);
        }
        self.doc.tables.insert(self.next_table - 1, look.clone());
        look
    }

    fn cell_content(&mut self, tc: &El, cell: CellRef, depth: usize, field: &mut FieldState) {
        let els: Vec<&El> = tc.els().collect();
        for (i, x) in els.iter().copied().enumerate() {
            match x.name.as_str() {
                // The paragraph Word must end a cell with after a table in
                // it isn't text of the cell when it holds none (after empty
                // ones there, the last of them).
                "w:p" if depth == 0 && i + 1 == els.len() && els[..i].iter().rposition(|e| e.name == "w:tbl").is_some_and(|t| els[t + 1..i].iter().all(|e| matches!(e.name.as_str(), "w:p" | "w:bookmarkStart" | "w:bookmarkEnd"))) => {
                    let before = self.doc.blocks.len();
                    self.para(x, Some(cell), field);
                    let blank = |d: &TextDoc, k: usize| d.para(k).is_some_and(|p| p.text.is_empty() && p.props.section.is_none() && p.props.inner.is_none() && p.props.cell == Some(cell));
                    let mut k = before;
                    while k > 0 && blank(&self.doc, k - 1) {
                        k -= 1;
                    }
                    let after_table = k > 0 && self.doc.para(k - 1).is_some_and(|p| p.props.inner.is_some() && p.props.cell.is_some_and(|c| (c.table, c.row, c.col) == (cell.table, cell.row, cell.col)));
                    if self.doc.blocks.len() == before + 1 && blank(&self.doc, before) && after_table {
                        self.doc.blocks.remove(before);
                    }
                }
                "w:p" => {
                    self.para(x, Some(cell), field);
                }
                "w:tbl" if depth == 0 => {
                    // A table in a cell: its paragraphs are in the outer
                    // cell and in their own cell of the inner table.
                    let before = self.doc.blocks.len();
                    self.table(x, 1, field);
                    for k in before..self.doc.blocks.len() {
                        self.doc.blocks.update(k, |b| {
                            if let Some(q) = b.as_para_mut() {
                                q.props.inner = q.props.cell;
                                q.props.cell = Some(cell);
                            }
                        });
                    }
                }
                "w:tbl" if depth < 8 => {
                    // Deeper tables: their text, a paragraph per cell paragraph.
                    let mut rows = Vec::new();
                    wrapped(x, "w:tr", &mut rows, 0);
                    for tr in rows {
                        let mut cells = Vec::new();
                        wrapped(tr, "w:tc", &mut cells, 0);
                        for inner in cells {
                            self.cell_content(inner, cell, depth + 1, field);
                        }
                    }
                    self.rep.note(Kind::Approximate, "tables three deep (their text kept in the cell)");
                }
                "w:sdt" => {
                    if let Some(c) = x.child("w:sdtContent") {
                        self.cell_content(c, cell, depth, field);
                    }
                }
                "w:commentRangeStart" | "w:commentRangeEnd" => self.comment_mark(x),
                "w:customXml" | "w:ins" | "w:moveTo" => self.cell_content(x, cell, depth, field),
                _ => {}
            }
        }
    }

    fn body(&mut self, body: &El) {
        let mut field = FieldState::default();
        for x in body.els() {
            match x.name.as_str() {
                "w:p" => {
                    self.para(x, None, &mut field);
                    if let Some(sp) = x.child("w:pPr").and_then(|p| p.child("w:sectPr")) {
                        // The section ends with this paragraph.
                        self.end_section(sp, false);
                    }
                }
                "w:tbl" => self.table(x, 0, &mut field),
                "w:sdt" => {
                    if let Some(c) = x.child("w:sdtContent") {
                        self.body(c);
                    }
                }
                "w:sectPr" => {
                    self.end_section(x, true);
                    self.section(x);
                }
                "w:commentRangeStart" | "w:commentRangeEnd" => self.comment_mark(x),
                "w:bookmarkStart" if !self.in_note => {
                    if let Some(n) = x.attr("w:name").filter(|n| !n.is_empty() && n.len() <= 256 && *n != "_GoBack") {
                        if self.open_marks.len() < 64 {
                            self.open_marks.push((n.to_string(), 0, true));
                        }
                    }
                }
                "w:customXml" | "w:ins" | "w:moveTo" => self.body(x),
                _ => {}
            }
        }
    }

    /// A section's `w:sectPr` read where it ends (the body's last one is the
    /// document's last section): the section's first paragraph gets its
    /// settings.
    fn end_section(&mut self, s: &El, _last: bool) {
        let first = (self.sec_from..self.doc.blocks.len()).find(|&k| self.doc.cell(k).is_none());
        let x = sect_settings(s);
        self.secs.push((first, x, page_setup(s)));
        self.sec_from = self.doc.blocks.len();
    }

    /// The sections read, onto their first paragraphs: settings, and a page
    /// setup of their own where it isn't the document's (the last section's).
    fn place_sections(&mut self) {
        for (i, (first, mut x, g)) in std::mem::take(&mut self.secs).into_iter().enumerate() {
            let Some(k) = first else { continue };
            x.page = (g != self.doc.page).then_some(g);
            // The first section starts the document, even where its first
            // paragraph comes after a table: only its columns and page matter.
            if (i > 0 && k > 0) || x.columns > 1 || x.page.is_some() {
                self.doc.blocks.update(k, |b| {
                    if let Some(q) = b.as_para_mut() {
                        q.props.section = Some(x);
                    }
                });
            }
        }
    }

    fn section(&mut self, s: &El) {
        self.doc.page = page_setup(s);
        // Word sets page borders per section; the last section's are the
        // document's.
        self.doc.settings.page_borders = s.child("w:pgBorders").map(|b| {
            let side = |a: &str, c: &str| b.child(a).or_else(|| b.child(c)).and_then(border);
            officina_text::model::PageBorders { top: side("w:top", "w:top"), bottom: side("w:bottom", "w:bottom"), start: side("w:left", "w:start"), end: side("w:right", "w:end"), from_page: b.attr("w:offsetFrom") == Some("page") }
        }).filter(|b| b.top.is_some() || b.bottom.is_some() || b.start.is_some() || b.end.is_some());
        // Other kinds count only where the document turns them on; turned
        // on, a kind without a part of its own is blank.
        let title = s.child("w:titlePg").is_some_and(on);
        if title {
            self.doc.first_page = Some(Margins::default());
        }
        if self.even_odd {
            self.doc.even_pages = Some(Margins::default());
        }
        for (tag, header) in [("w:headerReference", true), ("w:footerReference", false)] {
            let refs: Vec<&El> = s.children(tag).collect();
            for (kind, ty) in [(0usize, "default"), (1, "first"), (2, "even")] {
                let pick = match kind {
                    0 => refs.iter().find(|r| r.attr("w:type") == Some("default")).or(refs.iter().find(|r| r.attr("w:type").is_none())),
                    1 if title => refs.iter().find(|r| r.attr("w:type") == Some(ty)),
                    2 if self.even_odd => refs.iter().find(|r| r.attr("w:type") == Some(ty)),
                    _ => None,
                };
                let Some(target) = pick.and_then(|r| r.attr("r:id")).and_then(|id| self.rels.get(id)).map(|r| r.1.clone()) else { continue };
                let Some(hf) = self.margin_text(&target) else { continue };
                self.margin_parts.push((kind, header, target));
                *self.margin_slot(kind, header) = Some(hf);
            }
        }
    }

    /// Word's watermark: a VML shape in a header named for it, words on a
    /// text path or a picture. The first one found is the document's.
    fn watermark_in(&mut self, e: &El, target: &str) {
        use officina_text::model::{Watermark, MAX_WATERMARK_TEXT};
        if self.doc.settings.watermark.is_some() {
            return;
        }
        let mut picts = Vec::new();
        all_of(e, "w:pict", &mut picts, 0);
        let Some(sh) = picts.iter().find_map(|p| p.els().find(|x| is_watermark(x))) else { return };
        let style = vml_style(sh.attr("style").unwrap_or(""));
        let g = &self.doc.page;
        let content = (g.width - g.margin_start - g.margin_end).max(1440) as i64;
        if let Some(tp) = sh.child("v:textpath") {
            let text: String = tp.attr("string").unwrap_or("").chars().filter(|c| !c.is_control()).collect();
            let text = text.trim();
            if text.is_empty() {
                return;
            }
            let font = vml_style(tp.attr("style").unwrap_or("")).get("font-family").map(|f| f.trim_matches(|c| c == '"' || c == '\'' || c == ' ').to_string()).filter(|f| !f.is_empty() && f.len() <= MAX_WATERMARK_TEXT).map(|f| f.into());
            let rot = style.get("rotation").and_then(|r| r.trim_end_matches("fd").parse::<f64>().ok()).unwrap_or(0.0);
            // Turned off the level (Word's diagonal is 315°).
            let off = rot.rem_euclid(180.0);
            let diagonal = off > 1.0 && off < 179.0;
            let color = sh.attr("fillcolor").and_then(vml_color).unwrap_or(0xC0C0C0);
            let text: String = text[..text.floor_char_boundary(MAX_WATERMARK_TEXT)].to_string();
            self.doc.settings.watermark = Some(Watermark::Text { text: text.into(), font, color, diagonal });
        } else if let Some(d) = sh.child("v:imagedata") {
            let Some(rid) = d.attr("r:id").or_else(|| d.attr("o:relid")) else { return };
            let main = std::mem::replace(&mut self.rels, rels(self.archive, target).unwrap_or_default());
            let image = self.image_by_rel(rid);
            self.rels = main;
            let Some(image) = image else { return };
            let w = style.get("width").and_then(|v| vml_len(v)).unwrap_or(content);
            let scale = (w * 100 / content).clamp(1, 500) as u16;
            let washout = d.attr("gain").is_some() || d.attr("blacklevel").is_some();
            self.doc.settings.watermark = Some(Watermark::Picture { image, scale, washout });
        }
    }

    /// Where the header (or footer) of a kind (0 default, 1 first page, 2
    /// even pages) goes.
    fn margin_slot(&mut self, kind: usize, header: bool) -> &mut Option<HeaderFooter> {
        let m = match kind {
            1 => self.doc.first_page.get_or_insert_with(Margins::default),
            2 => self.doc.even_pages.get_or_insert_with(Margins::default),
            _ => return if header { &mut self.doc.header } else { &mut self.doc.footer },
        };
        if header { &mut m.header } else { &mut m.footer }
    }

    /// A header or footer part as one line of text, page fields as `{page}`.
    fn margin_text(&mut self, target: &str) -> Option<HeaderFooter> {
        let e = part(self.archive, target).ok().flatten()?;
        self.watermark_in(&e, target);
        let mut field = FieldState { in_margin: true, ..Default::default() };
        let mut text = String::new();
        let mut align = Align::Start;
        let mut first = true;
        for p in e.children("w:p") {
            let mut q = Para::default();
            self.runs(p, &mut q, None, &mut field);
            if q.text.trim().is_empty() {
                continue;
            }
            if first {
                align = p.child("w:pPr").map(|x| ppr(x, &mut self.rep)).and_then(|x| x.align).unwrap_or(Align::Start);
                first = false;
            } else {
                text.push(' ');
                self.rep.note(Kind::Approximate, "headers and footers of more than one line (joined)");
            }
            text.push_str(q.text.replace(['\t', '\u{2028}'], " ").trim());
        }
        if e.find("w:tbl").is_some() {
            self.rep.note(Kind::Approximate, "tables in headers and footers (their cells one under another)");
        }
        let shapes = {
            let mut v = Vec::new();
            all_of(&e, "w:pict", &mut v, 0);
            v.iter().any(|p| !p.els().any(is_watermark))
        };
        (!text.is_empty() || e.find("w:drawing").is_some() || shapes).then(|| HeaderFooter { text: text.chars().take(1000).collect(), align, paras: Vec::new() })
    }
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Stage {
    #[default]
    Outside,
    Instr,
    Result,
}

/// One complex field (`w:fldChar`) being read: its instruction, then its
/// result (fields nest: a table of contents holds page references).
#[derive(Default)]
struct Frame {
    stage: Stage,
    instr: String,
    /// Set at the separator once the complete TOC instruction is known.
    toc_result: bool,
    index_result: bool,
    bib_result: bool,
    figure_list: Option<CaptionKind>,
    sequence: Option<CaptionKind>,
    sequence_attrs: Option<CharAttrs>,
    /// A reference's result, as the file shows it.
    result: String,
}

/// The complex fields open where the reader is.
#[derive(Default)]
struct FieldState {
    stack: Vec<Frame>,
    /// Reading a header or footer: page number fields become placeholders.
    in_margin: bool,
    /// Reading a note: references stay text.
    in_note: bool,
    in_shape: bool,
}

/// Deepest nesting of complex fields read.
const MAX_FIELD_DEPTH: usize = 16;

impl FieldState {
    fn live_sequences(&self) -> bool {
        !self.in_margin && !self.in_note && !self.in_shape
    }
    fn shows_result(&self) -> bool {
        self.stack.iter().all(|f| match f.stage {
            Stage::Outside => true,
            Stage::Instr => false,
            Stage::Result => {
                !(self.in_margin && page_field(&f.instr).is_some())
                    && !(self.live_ref(&f.instr))
                    && !(self.live_sequences() && (citation_field(&f.instr).is_some() || xe_field(&f.instr).is_some()))
                    && (f.sequence.is_none() || !self.live_sequences())
                    && !(!self.in_shape && merge_field(&f.instr).is_some())
            }
        })
    }
    /// A reference this reader makes a field of (not in margins or notes).
    fn live_ref(&self, instr: &str) -> bool {
        !self.in_margin && !self.in_note && ref_field(instr).is_some()
    }
    /// Inside a table of contents' result.
    fn in_toc(&self) -> bool {
        self.stack.iter().any(|f| f.toc_result)
    }
    /// Inside an alphabetical index's result.
    fn in_index(&self) -> bool {
        self.stack.iter().any(|f| f.index_result)
    }
    /// Inside a bibliography's result.
    fn in_bib(&self) -> bool {
        self.stack.iter().any(|f| f.bib_result)
    }
}

/// A `HYPERLINK "target"` or `HYPERLINK \l "bookmark"` field's link.
pub(crate) fn hyperlink_field(instr: &str) -> Option<Arc<str>> {
    let rest = instr.trim_start();
    let head = rest.get(..9)?;
    if !head.eq_ignore_ascii_case("HYPERLINK") {
        return None;
    }
    let mut rest = rest[9..].trim_start();
    let mut anchor = false;
    let mut target: Option<String> = None;
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix('"') {
            let end = r.find('"').unwrap_or(r.len());
            if target.is_none() {
                target = Some(r[..end].to_string());
            } else if anchor {
                target = Some(format!("{}#{}", target.unwrap_or_default(), &r[..end]));
                anchor = false;
            }
            rest = r.get(end + 1..).unwrap_or("").trim_start();
        } else {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let w = &rest[..end];
            if w == "\\l" {
                anchor = true;
            } else if !w.starts_with('\\') && target.is_none() {
                target = Some(w.to_string());
            }
            rest = rest[end..].trim_start();
        }
    }
    let t = target.filter(|t| !t.is_empty())?;
    // A bookmark alone is "\l name": "#name"; the target given first otherwise.
    let t = if instr.contains("\\l") && !t.contains('#') && !t.contains(':') { format!("#{t}") } else { t };
    Some(Arc::from(&t[..t.floor_char_boundary(8192)]))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RefKind {
    Page,
    Text,
    Num,
    Note,
}

/// A reference field's kind and bookmark: `PAGEREF name`, `REF name`,
/// `REF name \r` (list number), or `NOTEREF name`.
fn ref_field(instr: &str) -> Option<(RefKind, &str)> {
    let mut w = instr.split_whitespace();
    let head = w.next()?.to_ascii_uppercase();
    let name = w.next()?.trim_matches('"');
    if name.is_empty() || name.starts_with('\\') {
        return None;
    }
    let kind = match head.as_str() {
        "PAGEREF" => RefKind::Page,
        "NOTEREF" => RefKind::Note,
        "REF" => {
            if w.any(|tok| matches!(tok.to_ascii_lowercase().as_str(), r"\r" | r"\n" | r"\w")) {
                RefKind::Num
            } else {
                RefKind::Text
            }
        }
        _ => return None,
    };
    Some((kind, name))
}

/// Decimal, incrementing caption fields. Other counters keep their cached result.
fn sequence_field(instr: &str) -> Option<CaptionKind> {
    let mut words = instr.split_whitespace();
    if !words.next()?.eq_ignore_ascii_case("SEQ") { return None; }
    let kind = CaptionKind::from_name(words.next()?.trim_matches('"'))?;
    while let Some(switch) = words.next() {
        if switch.eq_ignore_ascii_case(r"\n") { continue; }
        if switch != r"\*" { return None; }
        let format = words.next()?;
        if !format.eq_ignore_ascii_case("ARABIC") && !format.eq_ignore_ascii_case("MERGEFORMAT") { return None; }
    }
    Some(kind)
}

fn figure_index(instr: &str) -> Option<CaptionKind> {
    let mut words = instr.split_whitespace();
    if !words.next()?.eq_ignore_ascii_case("TOC") { return None; }
    words.find(|w| w.eq_ignore_ascii_case(r"\c"))?;
    CaptionKind::from_name(words.next()?.trim_matches('"'))
}

fn is_toc(instr: &str) -> bool {
    instr.split_whitespace().next().is_some_and(|w| w.eq_ignore_ascii_case("TOC"))
}

fn is_index(instr: &str) -> bool {
    instr.split_whitespace().next().is_some_and(|w| w.eq_ignore_ascii_case("INDEX"))
}

fn is_bibliography(instr: &str) -> bool {
    instr.split_whitespace().next().is_some_and(|w| w.eq_ignore_ascii_case("BIBLIOGRAPHY"))
}

fn drawing_alt(drawing: &El) -> Option<Arc<str>> {
    drawing
        .find("wp:docPr")
        .or_else(|| drawing.find("pic:cNvPr"))
        .and_then(|e| e.attr("descr"))
        .map(clean_alt)
        .filter(|s| !s.is_empty())
        .map(|s| Arc::from(s.as_str()))
}

fn merge_field(instr: &str) -> Option<String> {
    let rest = instr.trim_start();
    let head = rest.get(..10)?;
    if !head.eq_ignore_ascii_case("MERGEFIELD") {
        return None;
    }
    let after = rest.get(10..)?;
    if !after.starts_with(char::is_whitespace) {
        return None;
    }
    let after = after.trim_start();
    let name = if let Some(quoted) = after.strip_prefix('"') {
        quoted.split('"').next().unwrap_or("").trim().to_string()
    } else {
        after.split_whitespace().next().unwrap_or("").trim().to_string()
    };
    merge_field_name_ok(&name).then_some(name)
}

fn read_doc_properties(archive: &Archive, doc: &mut TextDoc) {
    if let Ok(Some(core)) = part(archive, "docProps/core.xml") {
        let take = |name: &str, allow_nl: bool| -> String {
            child_local(&core, name)
                .map(|x| clean_prop(&x.text(), allow_nl))
                .unwrap_or_default()
        };
        doc.props.title = take("title", false);
        doc.props.subject = take("subject", false);
        doc.props.author = take("creator", false);
        doc.props.keywords = take("keywords", false);
        doc.props.category = take("category", false);
        doc.props.comments = take("description", true);
        if take("contentStatus", false).eq_ignore_ascii_case("Final") {
            doc.props.marked_final = true;
        }
    }
    if let Ok(Some(custom)) = part(archive, "docProps/custom.xml") {
        for prop in custom.els().filter(|e| local_name(&e.name) == "property").take(128) {
            if prop.attr("name") == Some("_MarkAsFinal") {
                if let Some(val) = child_local(prop, "bool") {
                    if matches!(val.text().trim(), "true" | "1") {
                        doc.props.marked_final = true;
                    }
                }
            }
        }
    }
}

fn decode_hex_exact<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    let bytes = s.as_bytes();
    for (i, pair) in bytes.chunks_exact(2).enumerate() {
        let h = std::str::from_utf8(pair).ok()?;
        out[i] = u8::from_str_radix(h, 16).ok()?;
    }
    Some(out)
}

fn read_doc_verifier(prot: &El) -> Option<PasswordVerifier> {
    let salt = prot.attr("w:atriumSalt").and_then(decode_hex_exact::<16>)?;
    let hash = prot.attr("w:atriumHash").and_then(decode_hex_exact::<32>)?;
    Some(PasswordVerifier { salt, hash })
}

fn citation_field(instr: &str) -> Option<&str> {
    let mut words = instr.split_whitespace();
    if !words.next()?.eq_ignore_ascii_case("CITATION") {
        return None;
    }
    let tag = words.next()?.trim_matches('"');
    officina_text::model::bib_tag_ok(tag).then_some(tag)
}

/// Parses a Word `XE "Main"` or `XE "Main:Sub"` field instruction.
fn xe_field(instr: &str) -> Option<IndexEntry> {
    let rest = instr.trim_start();
    let head = rest.get(..2)?;
    if !head.eq_ignore_ascii_case("XE") {
        return None;
    }
    let after = rest.get(2..)?;
    if !after.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = after.trim_start();
    let (main, sub) = if let Some(r) = rest.strip_prefix('"') {
        let mut main = String::new();
        let mut sub: Option<String> = None;
        let mut chars = r.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(n) = chars.next() {
                    if let Some(s) = sub.as_mut() {
                        s.push(n);
                    } else {
                        main.push(n);
                    }
                }
            } else if c == '"' {
                break;
            } else if c == ':' && sub.is_none() {
                sub = Some(String::new());
            } else if let Some(s) = sub.as_mut() {
                s.push(c);
            } else {
                main.push(c);
            }
            if main.len() + sub.as_ref().map_or(0, String::len) > officina_text::model::MAX_INDEX_TEXT * 2 + 4 {
                break;
            }
        }
        (main, sub)
    } else {
        let tok = rest.split_whitespace().next()?;
        match tok.split_once(':') {
            Some((m, s)) => (m.to_string(), Some(s.to_string())),
            None => (tok.to_string(), None),
        }
    };
    IndexEntry::new(&main, sub.as_deref())
}

fn local_name(s: &str) -> &str {
    s.rsplit_once(':').map_or(s, |(_, l)| l)
}

fn child_local<'a>(e: &'a El, name: &str) -> Option<&'a El> {
    e.els().find(|k| local_name(&k.name) == name)
}

fn read_bib_sources(archive: &Archive, doc: &mut TextDoc) -> HashMap<String, SourceId> {
    let mut tags = HashMap::new();
    let names: Vec<String> = archive
        .entries
        .iter()
        .map(|e| e.name.as_str())
        .filter(|n| n.starts_with("customXml/") && n.ends_with(".xml") && !n.contains("Props"))
        .take(32)
        .map(str::to_string)
        .collect();
    for name in names {
        let Ok(Some(root)) = part(archive, &name) else { continue };
        if local_name(&root.name) != "Sources" {
            continue;
        }
        if let Some(style) = root.attr("StyleName").or_else(|| root.attr("SelectedStyle")).and_then(BibStyle::from_name) {
            doc.settings.bib_style = style;
        }
        for s in root.els().filter(|k| local_name(&k.name) == "Source").take(MAX_BIB_SOURCES) {
            let field = |n: &str| child_local(s, n).map(|x| x.text().trim().to_string()).unwrap_or_default();
            let tag = field("Tag");
            if tag.is_empty() || tags.contains_key(&tag) {
                continue;
            }
            let kind = SourceKind::from_docx_type(&field("SourceType"));
            let mut authors = Vec::new();
            if let Some(outer_a) = child_local(s, "Author") {
                let inner = child_local(outer_a, "Author").unwrap_or(outer_a);
                if let Some(nl) = child_local(inner, "NameList") {
                    for p in nl.els().filter(|k| local_name(&k.name) == "Person").take(64) {
                        let last = child_local(p, "Last").map(|x| x.text().trim().to_string()).unwrap_or_default();
                        let first = child_local(p, "First").map(|x| x.text().trim().to_string()).unwrap_or_default();
                        let middle = child_local(p, "Middle").map(|x| x.text().trim().to_string()).unwrap_or_default();
                        let given = [first.as_str(), middle.as_str()].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" ");
                        if !last.is_empty() && !given.is_empty() {
                            authors.push(format!("{last}, {given}"));
                        } else if !last.is_empty() {
                            authors.push(last);
                        } else if !given.is_empty() {
                            authors.push(given);
                        }
                    }
                } else if let Some(corp) = child_local(inner, "Corporate") {
                    let c = corp.text().trim().to_string();
                    if !c.is_empty() {
                        authors.push(c);
                    }
                }
            }
            let journal = {
                let j = field("JournalName");
                if !j.is_empty() {
                    j
                } else {
                    let c = field("ConferenceName");
                    if !c.is_empty() { c } else { field("InternetSiteTitle") }
                }
            };
            let candidate = BibSource {
                tag: tag.clone().into(),
                kind,
                author: authors.join("; ").into(),
                title: field("Title").into(),
                year: field("Year").into(),
                publisher: field("Publisher").into(),
                journal: journal.into(),
                url: field("URL").into(),
            };
            if let Some(clean) = candidate.sanitized() {
                if let Some(sid) = doc.sources.add(clean) {
                    tags.insert(tag, sid);
                }
            }
        }
        break;
    }
    tags
}

/// Parses `\o "1-N"` (depth) and `\n` (suppress page numbers) from a TOC field instruction.
fn toc_switches(instr: &str) -> Option<(Option<u8>, bool)> {
    let mut words = instr.split_whitespace();
    if !words.next()?.eq_ignore_ascii_case("TOC") {
        return None;
    }
    let mut depth: Option<u8> = None;
    let mut show_pages = true;
    let tokens: Vec<&str> = words.collect();
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        if tok.eq_ignore_ascii_case(r"\o") {
            if let Some(arg) = tokens.get(i + 1) {
                let s = arg.trim_matches('"');
                let hi = s.rsplit_once('-').map_or(s, |(_, b)| b);
                if let Ok(n) = hi.trim().parse::<u8>() {
                    if (1..=9).contains(&n) {
                        depth = Some(n);
                    }
                }
                i += 2;
                continue;
            }
        } else if tok.eq_ignore_ascii_case(r"\n") {
            match tokens.get(i + 1) {
                Some(next) if !next.starts_with('\\') => {
                    let s = next.trim_matches('"');
                    if let Some((a, b)) = s.split_once('-') {
                        if let (Ok(lo), Ok(hi)) = (a.trim().parse::<u8>(), b.trim().parse::<u8>()) {
                            if lo <= 1 && hi >= depth.unwrap_or(1) {
                                show_pages = false;
                            }
                        }
                    } else if s.trim().parse::<u8>().ok() == Some(1) && depth == Some(1) {
                        show_pages = false;
                    }
                    i += 2;
                    continue;
                }
                _ => {
                    show_pages = false;
                }
            }
        }
        i += 1;
    }
    Some((depth, show_pages))
}

/// `{page}` or `{pages}` for a page number field's instruction.
fn page_field(instr: &str) -> Option<&'static str> {
    match instr.split_whitespace().next().map(|s| s.to_ascii_uppercase()).as_deref() {
        Some("PAGE") => Some("{page}"),
        Some("NUMPAGES") | Some("SECTIONPAGES") => Some("{pages}"),
        _ => None,
    }
}

/// A VML `style` attribute's properties.
fn vml_style(s: &str) -> HashMap<String, String> {
    s.split(';')
        .take(64)
        .filter_map(|kv| {
            let (k, v) = kv.split_once(':')?;
            Some((k.trim().to_ascii_lowercase(), v.trim().to_string()))
        })
        .collect()
}

/// A VML length in twips (`pt`, `in`, `cm`, `mm`, `pc`, `px`, `emu`; no
/// unit is pixels).
fn vml_len(v: &str) -> Option<i64> {
    let v = v.trim();
    let split = v.find(|c: char| c.is_ascii_alphabetic() || c == '%').unwrap_or(v.len());
    let (n, unit) = v.split_at(split);
    let n: f64 = n.trim().parse().ok()?;
    if !n.is_finite() {
        return None;
    }
    let tw = match unit.trim() {
        "pt" => n * 20.0,
        "in" => n * 1440.0,
        "cm" => n * 567.0,
        "mm" => n * 56.7,
        "pc" => n * 240.0,
        "emu" => n / 635.0,
        "px" | "" => n * 15.0,
        _ => return None,
    };
    Some(tw.clamp(-1e7, 1e7) as i64)
}

/// A VML colour: `#rgb`, `#rrggbb` or a name, with anything after a
/// space (`[64]`, `window`) left off.
fn vml_color(v: &str) -> Option<u32> {
    let v = v.split_whitespace().next()?.trim();
    if let Some(h) = v.strip_prefix('#') {
        return match h.len() {
            6 => u32::from_str_radix(h, 16).ok(),
            3 => {
                let x = u32::from_str_radix(h, 16).ok()?;
                let (r, g, b) = ((x >> 8) & 0xF, (x >> 4) & 0xF, x & 0xF);
                Some((r * 17) << 16 | (g * 17) << 8 | b * 17)
            }
            _ => None,
        };
    }
    Some(match v.to_ascii_lowercase().as_str() {
        "black" => 0x000000,
        "white" => 0xFFFFFF,
        "red" => 0xFF0000,
        "green" => 0x008000,
        "lime" => 0x00FF00,
        "blue" => 0x0000FF,
        "yellow" => 0xFFFF00,
        "aqua" | "cyan" => 0x00FFFF,
        "fuchsia" | "magenta" => 0xFF00FF,
        "gray" | "grey" => 0x808080,
        "silver" => 0xC0C0C0,
        "maroon" => 0x800000,
        "navy" => 0x000080,
        "olive" => 0x808000,
        "purple" => 0x800080,
        "teal" => 0x008080,
        _ => return None,
    })
}


/// A raster picture's size in pixels from its header, for the formats the
/// document process can draw (PNG, JPEG, GIF, WebP).
pub fn pixel_size(b: &[u8]) -> Option<(u32, u32)> {
    let be32 = |i: usize| b.get(i..i + 4).map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]));
    let le16 = |i: usize| b.get(i..i + 2).map(|s| u16::from_le_bytes([s[0], s[1]]) as u32);
    let le24 = |i: usize| -> Option<u32> { Some(u32::from_le_bytes([*b.get(i)?, *b.get(i + 1)?, *b.get(i + 2)?, 0])) };
    let size = if b.starts_with(b"\x89PNG\r\n\x1a\n") && b.get(12..16) == Some(b"IHDR") {
        be32(16).zip(be32(20))
    } else if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        let be16 = |i: usize| -> Option<u32> { Some(u16::from_be_bytes([*b.get(i)?, *b.get(i + 1)?]) as u32) };
        let mut i = 2usize;
        let mut found = None;
        while i + 9 <= b.len() {
            if b[i] != 0xFF {
                i += 1;
                continue;
            }
            let m = b[i + 1];
            if (0xC0..=0xCF).contains(&m) && ![0xC4, 0xC8, 0xCC].contains(&m) {
                found = be16(i + 7).zip(be16(i + 5));
                break;
            }
            let seg = be16(i + 2)? as usize;
            if seg < 2 {
                break;
            }
            i += 2 + seg;
        }
        found
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        le16(6).zip(le16(8))
    } else if b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WEBP") {
        match b.get(12..16)? {
            b"VP8X" => Some((le24(24)? + 1, le24(27)? + 1)),
            b"VP8 " => Some((le16(26)? & 0x3FFF, le16(28)? & 0x3FFF)),
            b"VP8L" => {
                let bits = u32::from_le_bytes([*b.get(21)?, *b.get(22)?, *b.get(23)?, *b.get(24)?]);
                Some(((bits & 0x3FFF) + 1, ((bits >> 14) & 0x3FFF) + 1))
            }
            _ => None,
        }
    } else {
        // WMF, EMF, BMP: drawn by officina-pict in the apps.
        officina_pict::natural_size(b).map(|(_, w, h)| (w, h))
    };
    size.filter(|&(w, h)| (1..=65536).contains(&w) && (1..=65536).contains(&h))
}

/// Reads a `.docx`.
pub fn read(data: &[u8]) -> Result<(TextDoc, Loaded), DocxError> {
    let archive = Archive::open(data)?;
    let main = rels(&archive, "")?.into_values().find(|(k, _, _)| k == "officeDocument").map(|r| r.1).unwrap_or_else(|| "word/document.xml".into());
    let doc_xml = part(&archive, &main)?.ok_or_else(|| DocxError::Bad("no main document part".into()))?;
    let body = doc_xml.child("w:body").ok_or_else(|| DocxError::Bad("no document body".into()))?;
    let rels_main = rels(&archive, &main)?;
    let find = |kind: &str| rels_main.values().find(|r| r.0 == kind).map(|r| r.1.clone());
    let styles = match find("styles") {
        Some(p) => part(&archive, &p)?,
        None => None,
    };
    let numbering = match find("numbering") {
        Some(p) => part(&archive, &p)?,
        None => None,
    };
    let mut doc = TextDoc::new();
    doc.blocks.remove(0);
    let mut r = Reader { archive: &archive, doc, rep: Report::default(), styles: HashMap::new(), numbering: Numbering::read(numbering.as_ref()), rels: rels_main.clone(), images: HashMap::new(), next_table: 1, table_styles: HashMap::new(), pictures: 0, even_odd: false, boxes: Vec::new(), box_depth: 0, theme: None, shape_text: Vec::new(), in_shape: false, foot_xml: HashMap::new(), end_xml: HashMap::new(), foot_rels: HashMap::new(), end_rels: HashMap::new(), pending: Vec::new(), in_note: false, margin_parts: Vec::new(), comment_xml: HashMap::new(), comment_parent: HashMap::new(), comment_done: HashMap::new(), comment_ids: HashMap::new(), active: Vec::new(), revs: HashMap::new(), ins: None, break_rev: None, dels: Vec::new(), del_marks: Vec::new(), sub_dels: None, sub_base: 0, sub_del_marks: Vec::new(), ref_names: Vec::new(), ref_index: HashMap::new(), ref_shown: HashMap::new(), open_marks: Vec::new(), marks: HashMap::new(), note_marks: HashMap::new(), source_tags: HashMap::new(), sec_from: 0, secs: Vec::new(), drop: None, frame: None };
    read_doc_properties(&archive, &mut r.doc);
    r.source_tags = read_bib_sources(&archive, &mut r.doc);
    for (kind, key) in [("footnotes", "w:footnote"), ("endnotes", "w:endnote")] {
        let Some(p) = find(kind) else { continue };
        let Some(x) = part(&archive, &p)? else { continue };
        if let Some(sep) = x.children(key).find(|n| n.attr("w:type") == Some("separator")) {
            let s = read_note_separator(sep);
            if kind == "footnotes" {
                r.doc.settings.notes.footnote.separator = s;
            } else {
                r.doc.settings.notes.endnote.separator = s;
            }
        }
        let mut m = HashMap::new();
        // Separators and continuation notices aren't notes.
        for n in x.children(key).filter(|n| n.attr("w:type").is_none_or(|t| t == "normal")).take(MAX_NOTES) {
            if let Some(id) = n.attr("w:id") {
                m.insert(id.to_string(), n.clone());
            }
        }
        let nr = rels(&archive, &p)?;
        if kind == "footnotes" {
            r.foot_xml = m;
            r.foot_rels = nr;
        } else {
            r.end_xml = m;
            r.end_rels = nr;
        }
    }
    // Comments, and their threads and resolved state (paragraph ids tie the two).
    let mut comment_order = Vec::new();
    if let Some(x) = find("comments").map(|p| part(&archive, &p)).transpose()?.flatten() {
        let mut para_of = HashMap::new();
        for c in x.children("w:comment").take(MAX_COMMENTS) {
            let Some(id) = c.attr("w:id") else { continue };
            if let Some(pid) = c.children("w:p").last().and_then(|p| p.attr("w14:paraId")) {
                para_of.insert(pid.to_string(), id.to_string());
            }
            comment_order.push(id.to_string());
            r.comment_xml.insert(id.to_string(), c.clone());
        }
        if let Some(x) = find("commentsExtended").map(|p| part(&archive, &p)).transpose()?.flatten() {
            for e in x.children("w15:commentEx") {
                let Some(id) = e.attr("w15:paraId").and_then(|p| para_of.get(p)) else { continue };
                if e.attr("w15:done") == Some("1") {
                    r.comment_done.insert(id.clone(), true);
                }
                if let Some(parent) = e.attr("w15:paraIdParent").and_then(|p| para_of.get(p)) {
                    if parent != id {
                        r.comment_parent.insert(id.clone(), parent.clone());
                    }
                }
            }
        }
    }
    if let Some(p) = find("settings") {
        let st = part(&archive, &p)?;
        r.even_odd = st.as_ref().is_some_and(|s| s.child("w:evenAndOddHeaders").is_some_and(on));
        r.doc.tracking = st.as_ref().is_some_and(|s| s.child("w:trackRevisions").is_some_and(on));
        r.doc.settings.hyphenate = st.as_ref().is_some_and(|s| s.child("w:autoHyphenation").is_some_and(on));
        if let Some(s) = st.as_ref() {
            if let Some(fp) = s.child("w:footnotePr") {
                r.doc.settings.notes.footnote = read_note_pr(fp, r.doc.settings.notes.footnote);
            }
            if let Some(ep) = s.child("w:endnotePr") {
                r.doc.settings.notes.endnote = read_note_pr(ep, r.doc.settings.notes.endnote);
            }
            if let Some(prot) = s.child("w:documentProtection") {
                let enforced = prot.attr("w:enforcement").is_none_or(|v| matches!(v, "1" | "true" | "on"));
                if enforced {
                    let mode = match prot.attr("w:edit") {
                        Some("trackedChanges") => RestrictionMode::TrackedChangesOnly,
                        Some("comments") => RestrictionMode::CommentsOnly,
                        _ => RestrictionMode::ReadOnly,
                    };
                    let verifier = read_doc_verifier(prot);
                    r.doc.props.protection = Some(EditRestriction { mode, verifier });
                }
            }
        }
    }
    r.doc.styles.lists = r.numbering.defs.iter().map(|(k, v)| (*k, v.clone())).collect();
    r.doc.settings.page_color = doc_xml.child("w:background").and_then(|b| color(b.attr("w:color"))).filter(|&c| c != 0xFFFFFF);
    // Line numbers: Word sets them per section; the first section's here.
    if let Some(n) = doc_xml.child("w:body").and_then(|b| b.find("w:lnNumType")) {
        let restart = match n.attr("w:restart") {
            Some("continuous") => LineRestart::Continuous,
            Some("newSection") => LineRestart::Section,
            _ => LineRestart::Page,
        };
        // Word keeps the first number less one.
        let start = num(n.attr("w:start")).unwrap_or(0).clamp(0, MAX_LIST_START as i64 - 1) as u32 + 1;
        let count_by = num(n.attr("w:countBy")).unwrap_or(1).clamp(1, 100) as u16;
        let distance = twips(n.attr("w:distance")).unwrap_or(0).max(0);
        r.doc.settings.line_numbers = Some(LineNumbering { start, count_by, distance, restart });
    }
    if let Some(t) = find("theme").map(|p| part(&archive, &p)).transpose()?.flatten() {
        r.theme = Some(crate::pptx::read::read_theme(&t));
    }
    r.read_styles(styles.as_ref());
    r.body(body);
    for more in doc_xml.children("w:body").skip(1).take(16) {
        r.body(more);
    }
    // A frame at the very end: in a paragraph of its own.
    if let Some(o) = r.close_frame() {
        let a = r.doc.attrs.intern(CharAttrs { object: Some(o), ..CharAttrs::default() });
        r.doc.push_para(&OBJECT_CHAR.to_string(), 0, vec![(0, a)]);
    }
    r.place_sections();
    r.read_notes();
    r.read_margins();
    r.read_shape_text();
    r.read_replies(&comment_order);
    r.doc.notes.renumber();
    let lost = fields::bind_with_notes(&mut r.doc, &r.ref_names, &r.marks, &r.note_marks, &r.ref_shown);
    fields::relink_toc(&mut r.doc);
    fields::infer_toc_options(&mut r.doc);
    if lost > 0 {
        r.rep.note(Kind::Approximate, "cross-references to missing bookmarks (kept as text)");
    }
    // Deleted text and paragraph marks become tombstones; a mark is only
    // taken between paragraphs of one cell (or outside tables).
    let mut dels = std::mem::take(&mut r.dels);
    for (k, rev) in std::mem::take(&mut r.del_marks) {
        if k + 1 < r.doc.blocks.len() && r.doc.same_cell(k, k + 1) {
            if let (Some(a), Some(_)) = (r.doc.para(k), r.doc.para(k + 1)) {
                dels.push(((k, a.text.len() as u32), (k + 1, 0), rev));
            }
        } else {
            r.rep.note(Kind::Approximate, "deleted table rows and cell ends (kept)");
        }
    }
    r.doc.make_deletions(dels);
    if r.doc.blocks.is_empty() {
        r.doc.push_para("", 0, vec![]);
    }
    let paragraphs = r.doc.blocks.len() as u64;
    let pictures = r.pictures;
    let mut doc = r.doc;
    doc.take_changes();
    Ok((doc, Loaded { report: r.rep, paragraphs, pictures }))
}

#[cfg(test)]
mod field_tests {
    use super::hyperlink_field;

    #[test]
    fn hyperlink_fields() {
        let l = |s: &str| hyperlink_field(s).map(|a| a.to_string());
        assert_eq!(l(r#" HYPERLINK "https://example.org/" "#).as_deref(), Some("https://example.org/"));
        assert_eq!(l(r#"HYPERLINK \l "_Toc1" \h"#).as_deref(), Some("#_Toc1"));
        assert_eq!(l(r#"HYPERLINK "https://x.org/a" \l "part" \o "tip""#).as_deref(), Some("https://x.org/a#part"));
        assert_eq!(l("hyperlink mailto:a@b.c").as_deref(), Some("mailto:a@b.c"));
        assert_eq!(l("PAGEREF x"), None);
        assert_eq!(l("HYPERLINK"), None);
    }
}
