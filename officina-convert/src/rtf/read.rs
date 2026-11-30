//! Bounded `.rtf` reader for the sandboxed `officina-convert` worker.
//! Never panics or performs unchecked slicing on untrusted bytes.

use std::collections::HashMap;
use std::sync::Arc;

use officina_text::docprops::{clean_prop, merge_field_name_ok};
use officina_text::model::{Align, CellRef, CharAttrs, HeaderFooter, LineSpacing, ParaProps, TextDoc, VertAlign, OBJECT_CHAR};

use crate::report::{Kind, Report};

/// Maximum accepted RTF input bytes (32 MiB).
pub const MAX_RTF_BYTES: usize = 32 << 20;
/// Maximum brace group nesting depth.
pub const MAX_GROUP_DEPTH: usize = 128;
/// Maximum paragraphs accepted from one RTF stream.
pub const MAX_PARAS: usize = 100_000;
/// Maximum font table entries.
pub const MAX_FONTS: usize = 1024;
/// Maximum color table entries.
pub const MAX_COLORS: usize = 4096;
/// Maximum text buffered in one special destination group (`fonttbl`, `colortbl`, `info`, `fldinst`).
const MAX_DEST_BYTES: usize = 64 * 1024;

#[derive(Debug)]
pub enum RtfError {
    Bad(String),
}

impl std::fmt::Display for RtfError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RtfError::Bad(msg) => write!(f, "cannot read RTF: {msg}"),
        }
    }
}

impl std::error::Error for RtfError {}

#[derive(Debug, Default)]
pub struct Loaded {
    pub report: Report,
    pub paragraphs: u64,
    pub pictures: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dest {
    Body,
    Skip,
    FontTbl,
    ColorTbl,
    Info,
    InfoField(InfoField),
    Header,
    Footer,
    Field,
    FldInst,
    FldRslt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InfoField {
    Title,
    Subject,
    Author,
    Keywords,
    Category,
    Comments,
}

#[derive(Debug, Clone)]
struct State {
    attrs: CharAttrs,
    font_idx: Option<u32>,
    color_idx: Option<u32>,
    hl_idx: Option<u32>,
    uc: u8,
    dest: Dest,
    para: ParaProps,
    in_table: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            attrs: CharAttrs::default(),
            font_idx: None,
            color_idx: None,
            hl_idx: None,
            uc: 1,
            dest: Dest::Body,
            para: ParaProps::default(),
            in_table: false,
        }
    }
}

struct Parser<'a> {
    data: &'a [u8],
    pos: usize,
    doc: TextDoc,
    rep: Report,
    stack: Vec<State>,
    cur: State,
    fonts: HashMap<u32, Arc<str>>,
    colors: Vec<Option<u32>>,
    // Active body paragraph assembly
    text: String,
    runs: Vec<(u32, CharAttrs)>,
    para_props: ParaProps,
    skip_chars: u8,
    pending_cr: bool,
    // Table tracking
    next_table: u32,
    cur_row: u32,
    cur_col: u16,
    col_bounds: Vec<i32>,
    // Header / Footer assembly
    header_text: String,
    footer_text: String,
    // Destination accumulators
    font_buf: String,
    cur_font_id: Option<u32>,
    color_r: Option<u8>,
    color_g: Option<u8>,
    color_b: Option<u8>,
    color_seen_chan: bool,
    info_buf: String,
    fld_inst_buf: String,
    field_link: Option<Arc<str>>,
    field_merge: Option<String>,
    dest_group_depth: Option<usize>,
    in_field_group: Option<usize>,
}

impl<'a> Parser<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            doc: TextDoc::new(),
            rep: Report::default(),
            stack: Vec::with_capacity(16),
            cur: State::default(),
            fonts: HashMap::new(),
            colors: Vec::new(),
            text: String::new(),
            runs: Vec::new(),
            para_props: ParaProps::default(),
            skip_chars: 0,
            pending_cr: false,
            next_table: 1,
            cur_row: 0,
            cur_col: 0,
            col_bounds: Vec::new(),
            header_text: String::new(),
            footer_text: String::new(),
            font_buf: String::new(),
            cur_font_id: None,
            color_r: None,
            color_g: None,
            color_b: None,
            color_seen_chan: false,
            info_buf: String::new(),
            fld_inst_buf: String::new(),
            field_link: None,
            field_merge: None,
            dest_group_depth: None,
            in_field_group: None,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn resolve_attrs(&self) -> CharAttrs {
        let mut a = self.cur.attrs.clone();
        if let Some(fi) = self.cur.font_idx {
            if let Some(f) = self.fonts.get(&fi) {
                a.family = Some(f.clone());
            }
        }
        if let Some(ci) = self.cur.color_idx {
            if let Some(Some(rgb)) = self.colors.get(ci as usize) {
                a.color = Some(*rgb);
            }
        }
        if let Some(hi) = self.cur.hl_idx {
            if let Some(Some(rgb)) = self.colors.get(hi as usize) {
                a.highlight = Some(*rgb);
            }
        }
        if let Some(link) = &self.field_link {
            a.link = Some(link.clone());
        }
        a
    }

    fn push_str(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        match self.cur.dest {
            Dest::Body => {
                let a = self.resolve_attrs();
                let at = self.text.len() as u32;
                if self.runs.last().map(|r| &r.1) != Some(&a) {
                    self.runs.push((at, a));
                }
                self.text.push_str(s);
            }
            Dest::Header => {
                if self.header_text.len() + s.len() <= 2048 {
                    self.header_text.push_str(s);
                }
            }
            Dest::Footer => {
                if self.footer_text.len() + s.len() <= 2048 {
                    self.footer_text.push_str(s);
                }
            }
            Dest::FontTbl => {
                for ch in s.chars() {
                    if ch == ';' {
                        self.commit_font_entry();
                    } else if self.font_buf.len() < 128 && !ch.is_control() {
                        self.font_buf.push(ch);
                    }
                }
            }
            Dest::ColorTbl => {
                for ch in s.chars() {
                    if ch == ';' {
                        self.commit_color_entry();
                    }
                }
            }
            Dest::InfoField(_) => {
                if self.info_buf.len() + s.len() <= MAX_DEST_BYTES {
                    self.info_buf.push_str(s);
                }
            }
            Dest::FldInst => {
                if self.fld_inst_buf.len() + s.len() <= MAX_DEST_BYTES {
                    self.fld_inst_buf.push_str(s);
                }
            }
            Dest::FldRslt => {
                let a = self.resolve_attrs();
                let at = self.text.len() as u32;
                if self.runs.last().map(|r| &r.1) != Some(&a) {
                    self.runs.push((at, a));
                }
                self.text.push_str(s);
            }
            Dest::Skip | Dest::Info | Dest::Field => {}
        }
    }

    fn commit_font_entry(&mut self) {
        if let Some(id) = self.cur_font_id.take() {
            let name = self.font_buf.trim().trim_end_matches(';').trim();
            if !name.is_empty() && self.fonts.len() < MAX_FONTS {
                self.fonts.insert(id, Arc::from(name));
            }
        }
        self.font_buf.clear();
    }

    fn commit_color_entry(&mut self) {
        if self.colors.len() < MAX_COLORS {
            if self.color_seen_chan || self.color_r.is_some() || self.color_g.is_some() || self.color_b.is_some() {
                let r = self.color_r.unwrap_or(0) as u32;
                let g = self.color_g.unwrap_or(0) as u32;
                let b = self.color_b.unwrap_or(0) as u32;
                self.colors.push(Some((r << 16) | (g << 8) | b));
            } else {
                self.colors.push(None);
            }
        }
        self.color_r = None;
        self.color_g = None;
        self.color_b = None;
        self.color_seen_chan = false;
    }

    fn flush_para(&mut self, force: bool, cell: Option<CellRef>) {
        if !force && self.text.is_empty() && cell.is_none() {
            return;
        }
        if self.doc.blocks.len() >= MAX_PARAS {
            self.text.clear();
            self.runs.clear();
            return;
        }
        let text = std::mem::take(&mut self.text);
        let raw_runs = std::mem::take(&mut self.runs);
        let runs: Vec<(u32, u32)> = raw_runs
            .into_iter()
            .map(|(at, a)| (at, self.doc.attrs.intern(a)))
            .collect();
        let idx = self.doc.push_para(&text, 0, runs);
        let mut props = self.para_props.clone();
        if let Some(c) = cell {
            props.cell = Some(c);
            props.space_after = props.space_after.or(Some(0));
        } else {
            props.cell = None;
        }
        self.doc.blocks.update(idx, |b| {
            if let Some(p) = b.as_para_mut() {
                p.props = props;
            }
        });
    }

    fn flush_cell(&mut self) {
        let width = self
            .col_bounds
            .get(self.cur_col as usize)
            .map(|&right| {
                let left = self.cur_col.checked_sub(1).and_then(|i| self.col_bounds.get(i as usize).copied()).unwrap_or(0);
                (right - left).clamp(360, 15_840) as u32
            })
            .unwrap_or(2160);
        let cell = CellRef {
            table: self.next_table,
            row: self.cur_row,
            col: self.cur_col,
            width,
            ..Default::default()
        };
        self.flush_para(true, Some(cell));
        self.cur_col = self.cur_col.saturating_add(1);
    }

    fn push_byte_cp1252(&mut self, b: u8) {
        if self.skip_chars > 0 {
            self.skip_chars -= 1;
            return;
        }
        let ch = match b {
            0x80 => '€',
            0x82 => '‚',
            0x83 => 'ƒ',
            0x84 => '„',
            0x85 => '…',
            0x86 => '†',
            0x87 => '‡',
            0x88 => 'ˆ',
            0x89 => '‰',
            0x8A => 'Š',
            0x8B => '‹',
            0x8C => 'Œ',
            0x8E => 'Ž',
            0x91 => '‘',
            0x92 => '’',
            0x93 => '“',
            0x94 => '”',
            0x95 => '•',
            0x96 => '–',
            0x97 => '—',
            0x98 => '˜',
            0x99 => '™',
            0x9A => 'š',
            0x9B => '›',
            0x9C => 'œ',
            0x9E => 'ž',
            0x9F => 'Ÿ',
            _ => b as char,
        };
        let mut buf = [0u8; 4];
        self.push_str(ch.encode_utf8(&mut buf));
    }

    fn parse_control(&mut self) {
        let Some(first) = self.next() else { return };
        match first {
            b'{' | b'}' | b'\\' => {
                if self.skip_chars > 0 {
                    self.skip_chars -= 1;
                } else {
                    let ch = first as char;
                    let mut buf = [0u8; 4];
                    self.push_str(ch.encode_utf8(&mut buf));
                }
                return;
            }
            b'\'' => {
                let h1 = self.next().and_then(|b| (b as char).to_digit(16));
                let h2 = self.next().and_then(|b| (b as char).to_digit(16));
                if let (Some(a), Some(b)) = (h1, h2) {
                    let byte = ((a << 4) | b) as u8;
                    self.push_byte_cp1252(byte);
                }
                return;
            }
            b'*' => {
                self.pending_cr = true;
                return;
            }
            b'~' => {
                self.push_str("\u{00A0}");
                return;
            }
            b'_' => {
                self.push_str("\u{2011}");
                return;
            }
            b'-' => {
                self.push_str("\u{00AD}");
                return;
            }
            b'\n' | b'\r' => {
                if self.cur.dest == Dest::Body {
                    self.flush_para(true, None);
                }
                return;
            }
            _ => {}
        }

        if !first.is_ascii_alphabetic() {
            return;
        }
        let mut word = String::with_capacity(16);
        word.push(first as char);
        while let Some(b) = self.peek() {
            if b.is_ascii_alphabetic() {
                self.pos += 1;
                if word.len() < 32 {
                    word.push(b as char);
                }
            } else {
                break;
            }
        }
        // Optional signed numeric parameter
        let mut param: Option<i64> = None;
        let neg = if self.peek() == Some(b'-') {
            self.pos += 1;
            true
        } else {
            false
        };
        let mut digits = false;
        let mut num: i64 = 0;
        while let Some(b) = self.peek() {
            if b.is_ascii_digit() {
                self.pos += 1;
                digits = true;
                num = num.saturating_mul(10).saturating_add((b - b'0') as i64);
            } else {
                break;
            }
        }
        if digits {
            param = Some(if neg { -num } else { num });
        } else if neg {
            // Rewind stray '-'
            self.pos = self.pos.saturating_sub(1);
        }
        // Delimiter space belongs to the control word and is consumed.
        if self.peek() == Some(b' ') {
            self.pos += 1;
        }

        self.apply_control(&word, param);
    }

    fn apply_control(&mut self, word: &str, param: Option<i64>) {
        let mark_ignorable = std::mem::take(&mut self.pending_cr);
        if word == "bin" {
            let n = param.unwrap_or(0).max(0) as usize;
            let skip = n.min(self.data.len().saturating_sub(self.pos));
            self.pos += skip;
            return;
        }
        match word {
            "fonttbl" => {
                self.cur.dest = Dest::FontTbl;
                return;
            }
            "colortbl" => {
                self.cur.dest = Dest::ColorTbl;
                return;
            }
            "info" => {
                self.cur.dest = Dest::Info;
                return;
            }
            "header" | "headerr" | "headerl" | "headerf" => {
                self.cur.dest = Dest::Header;
                return;
            }
            "footer" | "footerr" | "footerl" | "footerf" => {
                self.cur.dest = Dest::Footer;
                return;
            }
            "field" => {
                self.cur.dest = Dest::Field;
                self.in_field_group = Some(self.stack.len());
                self.fld_inst_buf.clear();
                self.field_link = None;
                self.field_merge = None;
                return;
            }
            "fldinst" => {
                self.cur.dest = Dest::FldInst;
                self.fld_inst_buf.clear();
                return;
            }
            "fldrslt" => {
                self.cur.dest = Dest::FldRslt;
                return;
            }
            "stylesheet" | "pict" | "object" | "objdata" | "themedata" | "colorschememapping"
            | "latentstyles" | "datastore" | "xmlnstbl" | "rsidtbl" | "listtable" | "listoverridetable"
            | "revtbl" | "pgdsctbl" | "shpinst" => {
                self.cur.dest = Dest::Skip;
                return;
            }
            _ if mark_ignorable => {
                // Unknown `\*` destination: skip safely.
                self.cur.dest = Dest::Skip;
                return;
            }
            _ => {}
        }

        // Handle `\info` subfields.
        if matches!(self.cur.dest, Dest::Info | Dest::InfoField(_)) {
            self.info_buf.clear();
            let fld = match word {
                "title" => Some(InfoField::Title),
                "subject" => Some(InfoField::Subject),
                "author" => Some(InfoField::Author),
                "keywords" => Some(InfoField::Keywords),
                "category" => Some(InfoField::Category),
                "doccomm" => Some(InfoField::Comments),
                _ => None,
            };
            if let Some(f) = fld {
                self.cur.dest = Dest::InfoField(f);
            }
            return;
        }

        match self.cur.dest {
            Dest::FontTbl => {
                if word == "f" {
                    self.cur_font_id = param.filter(|&v| v >= 0 && v < MAX_FONTS as i64).map(|v| v as u32);
                    self.font_buf.clear();
                }
                return;
            }
            Dest::ColorTbl => {
                match word {
                    "red" => {
                        self.color_r = Some(param.unwrap_or(0).clamp(0, 255) as u8);
                        self.color_seen_chan = true;
                    }
                    "green" => {
                        self.color_g = Some(param.unwrap_or(0).clamp(0, 255) as u8);
                        self.color_seen_chan = true;
                    }
                    "blue" => {
                        self.color_b = Some(param.unwrap_or(0).clamp(0, 255) as u8);
                        self.color_seen_chan = true;
                    }
                    _ => {}
                }
                return;
            }
            Dest::Skip => return,
            _ => {}
        }

        match word {
            "u" => {
                let code = param.unwrap_or(0);
                let cp = if code < 0 { (65536 + code) as u32 } else { code as u32 };
                let ch = char::from_u32(cp).unwrap_or('\u{FFFD}');
                let mut buf = [0u8; 4];
                self.push_str(ch.encode_utf8(&mut buf));
                self.skip_chars = self.cur.uc;
            }
            "uc" => {
                self.cur.uc = param.unwrap_or(1).clamp(0, 16) as u8;
            }
            "par" => {
                match self.cur.dest {
                    Dest::Header => self.header_text.push(' '),
                    Dest::Footer => self.footer_text.push(' '),
                    Dest::Body if self.cur.in_table => self.push_str("\u{2028}"),
                    Dest::Body => self.flush_para(true, None),
                    _ => {}
                }
            }
            "line" => self.push_str("\u{2028}"),
            "tab" => self.push_str("\t"),
            "page" => {
                if self.cur.dest == Dest::Body && !self.text.is_empty() {
                    self.flush_para(true, None);
                }
                self.para_props.page_break_before = Some(true);
            }
            "emdash" => self.push_str("—"),
            "endash" => self.push_str("–"),
            "lquote" => self.push_str("‘"),
            "rquote" => self.push_str("’"),
            "ldblquote" => self.push_str("“"),
            "rdblquote" => self.push_str("”"),
            "bullet" => self.push_str("•"),
            "plain" => {
                self.cur.attrs = CharAttrs::default();
                self.cur.font_idx = None;
                self.cur.color_idx = None;
                self.cur.hl_idx = None;
            }
            "pard" => {
                self.para_props = ParaProps::default();
                self.cur.para = ParaProps::default();
                self.cur.in_table = false;
            }
            "b" => self.cur.attrs.bold = Some(param != Some(0)),
            "i" => self.cur.attrs.italic = Some(param != Some(0)),
            "ul" => self.cur.attrs.underline = Some(param != Some(0)),
            "ulnone" => self.cur.attrs.underline = Some(false),
            "strike" => self.cur.attrs.strike = Some(param != Some(0)),
            "v" => self.cur.attrs.hidden = Some(param != Some(0)),
            "super" => self.cur.attrs.vert = Some(VertAlign::Super),
            "sub" => self.cur.attrs.vert = Some(VertAlign::Sub),
            "nosupersub" => self.cur.attrs.vert = None,
            "fs" => {
                if let Some(sz) = param.filter(|&s| (2..=3276).contains(&s)) {
                    self.cur.attrs.size = Some(sz as u16);
                }
            }
            "f" => {
                if let Some(fi) = param.filter(|&v| v >= 0 && v < MAX_FONTS as i64) {
                    self.cur.font_idx = Some(fi as u32);
                }
            }
            "cf" => {
                if let Some(ci) = param.filter(|&v| v >= 0 && v < MAX_COLORS as i64) {
                    self.cur.color_idx = Some(ci as u32);
                }
            }
            "highlight" | "cb" => {
                if let Some(hi) = param.filter(|&v| v >= 0 && v < MAX_COLORS as i64) {
                    self.cur.hl_idx = Some(hi as u32);
                }
            }
            "ql" => self.para_props.align = Some(Align::Start),
            "qc" => self.para_props.align = Some(Align::Center),
            "qr" => self.para_props.align = Some(Align::End),
            "qj" => self.para_props.align = Some(Align::Justify),
            "li" => {
                if let Some(v) = param {
                    self.para_props.indent_start = Some(v.clamp(-31_680, 31_680) as i32);
                }
            }
            "ri" => {
                if let Some(v) = param {
                    self.para_props.indent_end = Some(v.clamp(-31_680, 31_680) as i32);
                }
            }
            "fi" => {
                if let Some(v) = param {
                    self.para_props.first_line = Some(v.clamp(-31_680, 31_680) as i32);
                }
            }
            "sb" => {
                if let Some(v) = param {
                    self.para_props.space_before = Some(v.clamp(0, 31_680) as i32);
                }
            }
            "sa" => {
                if let Some(v) = param {
                    self.para_props.space_after = Some(v.clamp(0, 31_680) as i32);
                }
            }
            "sl" => {
                if let Some(v) = param {
                    if v < 0 {
                        self.para_props.line_spacing = Some(LineSpacing::Exact((-v).clamp(20, 31_680) as i32));
                    } else if v > 0 {
                        let mult = (v * 100 / 240).clamp(50, 500) as u16;
                        self.para_props.line_spacing = Some(LineSpacing::Multiple(mult));
                    }
                }
            }
            "outlinelevel" => {
                if let Some(l) = param.filter(|&l| (0..=8).contains(&l)) {
                    let lvl = (l + 1) as u8;
                    self.para_props.outline_level = Some(lvl);
                }
            }
            "paperw" => {
                if let Some(v) = param.filter(|&v| (1440..=63_360).contains(&v)) {
                    self.doc.page.width = v as i32;
                }
            }
            "paperh" => {
                if let Some(v) = param.filter(|&v| (1440..=63_360).contains(&v)) {
                    self.doc.page.height = v as i32;
                }
            }
            "margl" => {
                if let Some(v) = param.filter(|&v| (0..=31_680).contains(&v)) {
                    self.doc.page.margin_start = v as i32;
                }
            }
            "margr" => {
                if let Some(v) = param.filter(|&v| (0..=31_680).contains(&v)) {
                    self.doc.page.margin_end = v as i32;
                }
            }
            "margt" => {
                if let Some(v) = param.filter(|&v| (0..=31_680).contains(&v)) {
                    self.doc.page.margin_top = v as i32;
                }
            }
            "margb" => {
                if let Some(v) = param.filter(|&v| (0..=31_680).contains(&v)) {
                    self.doc.page.margin_bottom = v as i32;
                }
            }
            "trowd" => {
                self.col_bounds.clear();
                self.cur_col = 0;
            }
            "cellx" => {
                if let Some(x) = param {
                    if self.col_bounds.len() < 64 {
                        self.col_bounds.push(x.clamp(1, 31_680) as i32);
                    }
                }
            }
            "intbl" => self.cur.in_table = true,
            "cell" => self.flush_cell(),
            "row" => {
                self.cur_row = self.cur_row.saturating_add(1);
                self.cur_col = 0;
                if self.cur_row == 0 {
                    self.next_table = self.next_table.saturating_add(1);
                }
            }
            _ => {}
        }
    }

    fn finish_group(&mut self) {
        if let Dest::InfoField(field) = self.cur.dest {
            let val = clean_prop(&self.info_buf, field == InfoField::Comments);
            match field {
                InfoField::Title => self.doc.props.title = val,
                InfoField::Subject => self.doc.props.subject = val,
                InfoField::Author => self.doc.props.author = val,
                InfoField::Keywords => self.doc.props.keywords = val,
                InfoField::Category => self.doc.props.category = val,
                InfoField::Comments => self.doc.props.comments = val,
            }
            self.info_buf.clear();
        }
        if self.cur.dest == Dest::FontTbl && !self.font_buf.is_empty() {
            self.commit_font_entry();
        }
        if self.cur.dest == Dest::FldInst {
            let instr = self.fld_inst_buf.trim();
            if let Some(url) = parse_rtf_hyperlink(instr) {
                self.field_link = Some(Arc::from(url.as_str()));
            } else if let Some(mf) = parse_rtf_mergefield(instr) {
                self.field_merge = Some(mf);
            }
        }
        let exiting_field = self.in_field_group == Some(self.stack.len());
        if let Some(prev) = self.stack.pop() {
            self.cur = prev;
        }
        if exiting_field {
            self.in_field_group = None;
            if let Some(mf) = self.field_merge.take() {
                let mut a = self.resolve_attrs();
                a.merge_field = Some(Arc::from(mf.as_str()));
                a.link = None;
                let at = self.text.len() as u32;
                if self.runs.last().map(|r| &r.1) != Some(&a) {
                    self.runs.push((at, a));
                }
                self.text.push(OBJECT_CHAR);
            }
            self.field_link = None;
        }
        let _ = self.dest_group_depth;
    }

    fn parse(mut self) -> Result<(TextDoc, Loaded), RtfError> {
        // Must start with `{\rtf` (allowing leading whitespace).
        while self.peek().is_some_and(|b| b.is_ascii_whitespace()) {
            self.pos += 1;
        }
        if !self.data.get(self.pos..self.pos + 5).is_some_and(|s| s == b"{\\rtf") {
            return Err(RtfError::Bad("missing {\\rtf header".into()));
        }
        self.doc.blocks.remove(0);

        while let Some(b) = self.next() {
            match b {
                b'{' => {
                    if self.stack.len() >= MAX_GROUP_DEPTH {
                        self.rep.note(Kind::Dropped, "deeply nested RTF groups");
                        return Err(RtfError::Bad("group nesting exceeds limit".into()));
                    }
                    self.stack.push(self.cur.clone());
                    self.pending_cr = false;
                }
                b'}' => {
                    self.finish_group();
                }
                b'\\' => {
                    self.parse_control();
                }
                b'\r' | b'\n' => {}
                0..=0x7F => {
                    if self.skip_chars > 0 {
                        self.skip_chars -= 1;
                    } else {
                        let ch = b as char;
                        let mut buf = [0u8; 4];
                        self.push_str(ch.encode_utf8(&mut buf));
                    }
                }
                _ => {
                    self.push_byte_cp1252(b);
                }
            }
        }

        if !self.text.is_empty() || self.doc.blocks.is_empty() {
            self.flush_para(true, None);
        }
        let hdr = self.header_text.trim();
        if !hdr.is_empty() {
            self.doc.header = Some(HeaderFooter::line(hdr, Align::Start));
        }
        let ftr = self.footer_text.trim();
        if !ftr.is_empty() {
            self.doc.footer = Some(HeaderFooter::line(ftr, Align::Start));
        }
        // Validate page geometry bounds cleanly.
        if self.doc.page.margin_start + self.doc.page.margin_end + 720 > self.doc.page.width {
            self.doc.page.margin_start = 1440;
            self.doc.page.margin_end = 1440;
        }
        if self.doc.page.margin_top + self.doc.page.margin_bottom + 720 > self.doc.page.height {
            self.doc.page.margin_top = 1440;
            self.doc.page.margin_bottom = 1440;
        }
        let paragraphs = self.doc.blocks.len() as u64;
        self.doc.take_changes();
        Ok((self.doc, Loaded { report: self.rep, paragraphs, pictures: 0 }))
    }
}

fn parse_rtf_hyperlink(instr: &str) -> Option<String> {
    let rest = instr.trim_start();
    let head = rest.get(..9)?;
    if !head.eq_ignore_ascii_case("HYPERLINK") {
        return None;
    }
    let after = rest.get(9..)?.trim_start();
    let url = if let Some(q) = after.strip_prefix('"') {
        q.split('"').next().unwrap_or("")
    } else {
        after.split_whitespace().next().unwrap_or("")
    };
    let clean: String = url.chars().filter(|c| !c.is_control()).take(2048).collect();
    (!clean.is_empty()).then_some(clean)
}

fn parse_rtf_mergefield(instr: &str) -> Option<String> {
    let rest = instr.trim_start();
    let head = rest.get(..10)?;
    if !head.eq_ignore_ascii_case("MERGEFIELD") {
        return None;
    }
    let after = rest.get(10..)?.trim_start();
    let name = if let Some(q) = after.strip_prefix('"') {
        q.split('"').next().unwrap_or("")
    } else {
        after.split_whitespace().next().unwrap_or("")
    };
    merge_field_name_ok(name).then(|| name.trim().to_string())
}

/// Reads an `.rtf` document into [`TextDoc`]. Never panics on any untrusted byte input.
pub fn read(data: &[u8]) -> Result<(TextDoc, Loaded), RtfError> {
    if data.len() > MAX_RTF_BYTES {
        return Err(RtfError::Bad("RTF file exceeds 32 MiB limit".into()));
    }
    Parser::new(data).parse()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtf_parses_formatting_info_unicode_and_merge_fields() {
        let rtf = br#"{\rtf1\ansi\deff0
{\fonttbl{\f0 Arial;}{\f1 IBM Plex Mono;}}
{\colortbl;\red255\green0\blue0;\red255\green255\blue0;}
{\info{\title Sample RTF}{\author Alice}{\keywords rtf,test}}
\qc\b Bold \i Italic \cf1 Red \f1 Mono \u8212? {\field{\*\fldinst MERGEFIELD "Customer"}{\fldrslt <<Customer>>}}\par
\ql Normal line with \u233?clair.\par
}"#;
        let (doc, loaded) = read(rtf).unwrap();
        assert_eq!(doc.props.title, "Sample RTF");
        assert_eq!(doc.props.author, "Alice");
        assert_eq!(doc.props.keywords, "rtf,test");
        assert!(loaded.paragraphs >= 2);
        let p0 = doc.para(0).unwrap();
        assert_eq!(p0.props.align, Some(Align::Center));
        assert!(p0.text.contains("Bold Italic Red Mono — "));
        assert!(p0.text.contains(OBJECT_CHAR));
        let p1 = doc.para(1).unwrap();
        assert_eq!(p1.text, "Normal line with éclair.");
    }

    #[test]
    fn hostile_rtf_never_panics() {
        let seeds: &[&[u8]] = &[
            b"",
            b"not rtf",
            b"{\\rtf1",
            b"{\\rtf1\\bin999999999 abc}",
            b"{\\rtf1\\bin-5 abc}",
            b"{\\rtf1\\'zz\\'f}",
            b"{\\rtf1\\u-9999999\\u999999999\\uc99 abc}",
        ];
        for s in seeds {
            let _ = read(s);
        }
        // Deep brace nesting rejected safely.
        let deep = format!("{{\\rtf1{}}}", "{".repeat(MAX_GROUP_DEPTH + 10));
        assert!(read(deep.as_bytes()).is_err());

        // Pseudo-random fuzz mutations never panic.
        let base = br#"{\rtf1\ansi{\fonttbl{\f0 Sans;}}{\colortbl;\red1\green2\blue3;}\b Hi\par}"#;
        let mut x: u64 = 0x1234_5678_9abc_def0;
        for _ in 0..500 {
            let mut buf = base.to_vec();
            for _ in 0..8 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let idx = (x as usize) % buf.len();
                buf[idx] = (x >> 8) as u8;
            }
            let _ = read(&buf);
        }
    }
}
