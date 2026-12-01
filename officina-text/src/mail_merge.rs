//! Mail merge: CSV & tabular sources, merge fields, live preview, single-doc & per-record output.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use crate::docprops::merge_field_name_ok;
use crate::model::{AttrId, Block, Para, TextDoc, OBJECT_CHAR};
use crate::ops::{Fragment, TextOp};

/// Maximum CSV input size accepted (16 MiB).
pub const MAX_CSV_BYTES: usize = 16 * 1024 * 1024;
/// Maximum number of data rows kept in a merge source.
pub const MAX_MERGE_ROWS: usize = 10_000;
/// Maximum number of columns kept in a merge source.
pub const MAX_MERGE_COLS: usize = 256;

/// One tabular data source for mail merge (from CSV or a Sheets workbook).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeSource {
    pub label: String,
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

impl MergeSource {
    pub fn from_rows(label: &str, headers: Vec<String>, mut rows: Vec<Vec<String>>) -> Result<Self, &'static str> {
        if headers.is_empty() {
            return Err("merge source has no header columns");
        }
        let ncols = headers.len().min(MAX_MERGE_COLS);
        let mut clean_headers = Vec::with_capacity(ncols);
        let mut seen = HashMap::<String, usize>::new();
        for (i, h) in headers.into_iter().take(ncols).enumerate() {
            let trimmed = h.trim();
            let base = if trimmed.is_empty() {
                format!("Column{}", i + 1)
            } else {
                trimmed.chars().filter(|c| !c.is_control()).take(128).collect()
            };
            let count = seen.entry(base.clone()).or_insert(0);
            *count += 1;
            let name = if *count == 1 { base } else { format!("{base}_{count}") };
            clean_headers.push(name);
        }
        rows.truncate(MAX_MERGE_ROWS);
        for row in &mut rows {
            row.truncate(ncols);
            if row.len() < ncols {
                row.resize(ncols, String::new());
            }
        }
        Ok(Self { label: label.to_string(), headers: clean_headers, rows })
    }

    /// Bounded RFC 4180 CSV/TSV parser (UTF-8 with BOM strip, fallback to Windows-1252).
    pub fn from_csv_bytes(bytes: &[u8], label: &str) -> Result<Self, &'static str> {
        if bytes.is_empty() {
            return Err("empty merge file");
        }
        if bytes.len() > MAX_CSV_BYTES {
            return Err("merge file exceeds 16 MiB limit");
        }
        let slice = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
        let owned;
        let text = match std::str::from_utf8(slice) {
            Ok(s) => s,
            Err(_) => {
                owned = slice.iter().map(|&b| latin1_or_cp1252(b)).collect::<String>();
                &owned
            }
        };
        let sep = detect_separator(text);
        let mut parsed = parse_delimited(text, sep, MAX_MERGE_ROWS + 1, MAX_MERGE_COLS);
        // Drop trailing empty line if any.
        while parsed.last().is_some_and(|r| r.len() == 1 && r[0].is_empty()) {
            parsed.pop();
        }
        if parsed.is_empty() {
            return Err("merge file has no rows");
        }
        let headers = parsed.remove(0);
        Self::from_rows(label, headers, parsed)
    }

    pub fn record_count(&self) -> usize {
        self.rows.len()
    }

    pub fn record_map(&self, idx: usize) -> Option<HashMap<Arc<str>, Arc<str>>> {
        let row = self.rows.get(idx)?;
        let mut map = HashMap::with_capacity(self.headers.len());
        for (h, val) in self.headers.iter().zip(row.iter()) {
            map.insert(Arc::from(h.as_str()), Arc::from(val.as_str()));
        }
        Some(map)
    }
}

fn latin1_or_cp1252(b: u8) -> char {
    match b {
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
    }
}

fn detect_separator(text: &str) -> char {
    let line = text.lines().next().unwrap_or("");
    let commas = line.matches(',').count();
    let tabs = line.matches('\t').count();
    let semis = line.matches(';').count();
    if tabs > commas && tabs >= semis {
        '\t'
    } else if commas == 0 && semis > 0 {
        ';'
    } else {
        ','
    }
}

fn parse_delimited(text: &str, sep: char, max_rows: usize, max_cols: usize) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut cell = String::new();
    let mut chars = text.chars().peekable();
    let mut in_quotes = false;
    let mut at_field_start = true;

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cell.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cell.push(ch);
            }
        } else if ch == '"' && at_field_start {
            in_quotes = true;
            at_field_start = false;
        } else if ch == sep {
            if row.len() < max_cols {
                row.push(std::mem::take(&mut cell));
            } else {
                cell.clear();
            }
            at_field_start = true;
        } else if ch == '\r' || ch == '\n' {
            if ch == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            if row.len() < max_cols {
                row.push(std::mem::take(&mut cell));
            } else {
                cell.clear();
            }
            rows.push(std::mem::take(&mut row));
            if rows.len() >= max_rows {
                return rows;
            }
            at_field_start = true;
        } else {
            cell.push(ch);
            at_field_start = false;
        }
    }
    if !cell.is_empty() || !row.is_empty() {
        if row.len() < max_cols {
            row.push(cell);
        }
        rows.push(row);
    }
    rows
}

impl TextDoc {
    /// Ops that insert a mail merge field `name` at `(block, at)`.
    pub fn insert_merge_field_ops(&mut self, block: usize, at: u32, name: &str, base: AttrId) -> Vec<TextOp> {
        let trimmed = name.trim();
        if !merge_field_name_ok(trimmed) {
            return Vec::new();
        }
        let Some(p) = self.para(block) else { return Vec::new() };
        let at = at.min(p.text.len() as u32);
        if !p.text.is_char_boundary(at as usize) {
            return Vec::new();
        }
        let mut attrs = self.attrs.get(base).clone();
        attrs.object = None;
        attrs.diagram = None;
        attrs.note = None;
        attrs.field = None;
        attrs.sequence = None;
        attrs.index_entry = None;
        attrs.equation = None;
        attrs.deleted = None;
        attrs.conflict = None;
        attrs.merge_field = Some(Arc::from(trimmed));
        let attr = self.attrs.intern(attrs);
        vec![TextOp::Splice {
            block: block as u32,
            at,
            del: 0,
            ins: Fragment { text: OBJECT_CHAR.to_string(), runs: vec![(0, attr)] },
        }]
    }

    /// Unique mail merge field names appearing in body, notes, or headers/footers.
    pub fn merge_fields_present(&self) -> Vec<String> {
        let mut out = BTreeSet::new();
        let mut scan = |p: &Para| {
            if !p.text.contains(OBJECT_CHAR) {
                return;
            }
            for (s, e, a) in p.spans() {
                if s < e {
                    if let Some(mf) = &self.attrs.get(a).merge_field {
                        out.insert(mf.to_string());
                    }
                }
            }
        };
        for b in self.blocks.iter() {
            if let Some(p) = b.as_para() {
                scan(p);
            }
        }
        for (_, note) in self.notes.iter() {
            for p in &note.paras {
                scan(p);
            }
        }
        for hf in self.all_margins() {
            for p in &hf.paras {
                scan(p);
            }
        }
        out.into_iter().collect()
    }
}

fn replace_merge_fields_in_para(doc: &mut TextDoc, p: &mut Para, record: &HashMap<Arc<str>, Arc<str>>) {
    if !p.text.contains(OBJECT_CHAR) {
        return;
    }
    let spans: Vec<(u32, u32, AttrId)> = p.spans().collect();
    let mut new_text = String::with_capacity(p.text.len());
    let mut new_runs: Vec<(u32, AttrId)> = Vec::new();
    for (s, e, a) in spans {
        if s >= e {
            continue;
        }
        let attrs = doc.attrs.get(a).clone();
        if let Some(mf) = &attrs.merge_field {
            let val = record.get(mf.as_ref()).map_or("", |v| v.as_ref());
            let mut plain = attrs.clone();
            plain.merge_field = None;
            let pa = doc.attrs.intern(plain);
            for ch in p.text[s as usize..e as usize].chars() {
                let start = new_text.len() as u32;
                if ch == OBJECT_CHAR {
                    if !val.is_empty() {
                        if new_runs.last().map(|r| r.1) != Some(pa) {
                            new_runs.push((start, pa));
                        }
                        new_text.push_str(val);
                    }
                } else {
                    if new_runs.last().map(|r| r.1) != Some(a) {
                        new_runs.push((start, a));
                    }
                    new_text.push(ch);
                }
            }
        } else {
            let start = new_text.len() as u32;
            if new_runs.last().map(|r| r.1) != Some(a) {
                new_runs.push((start, a));
            }
            new_text.push_str(&p.text[s as usize..e as usize]);
        }
    }
    p.text = new_text;
    if new_runs.is_empty() {
        new_runs.push((0, 0));
    }
    p.runs = new_runs;
    p.normalize();
}

/// Produces one standalone document with all merge fields filled from `record`.
pub fn apply_record(template: &TextDoc, record: &HashMap<Arc<str>, Arc<str>>) -> TextDoc {
    let mut doc = template.clone();
    doc.merge_preview = None;
    for i in 0..doc.blocks.len() {
        if let Some(mut p) = doc.para(i).cloned() {
            replace_merge_fields_in_para(&mut doc, &mut p, record);
            doc.blocks.update(i, |b| *b = Block::Para(p));
        }
    }
    let note_ids: Vec<_> = doc.notes.iter().map(|(id, _)| id).collect();
    for id in note_ids {
        if let Some(mut note) = doc.notes.get(id).map(|a| (**a).clone()) {
            for p in &mut note.paras {
                replace_merge_fields_in_para(&mut doc, p, record);
            }
            doc.notes.set(id, Some(note));
        }
    }
    let mut hdr = doc.header.take();
    let mut ftr = doc.footer.take();
    let mut fp = doc.first_page.take();
    let mut ep = doc.even_pages.take();
    let (fh, ff) = fp.as_mut().map_or((None, None), |m| (m.header.as_mut(), m.footer.as_mut()));
    let (eh, ef) = ep.as_mut().map_or((None, None), |m| (m.header.as_mut(), m.footer.as_mut()));
    for hf in [hdr.as_mut(), ftr.as_mut(), fh, ff, eh, ef].into_iter().flatten() {
        for p in &mut hf.paras {
            replace_merge_fields_in_para(&mut doc, p, record);
        }
        // Also substitute `«Name»` in plain header/footer text if present.
        for (k, v) in record {
            let pat = format!("«{k}»");
            if hf.text.contains(&pat) {
                hf.text = hf.text.replace(&pat, v);
            }
        }
    }
    doc.header = hdr;
    doc.footer = ftr;
    doc.first_page = fp;
    doc.even_pages = ep;
    doc
}

/// Merges every record in `source` into one multi-page document (each record
/// after the first starts on a fresh page).
pub fn merge_to_one_doc(template: &TextDoc, source: &MergeSource) -> Result<TextDoc, &'static str> {
    if source.rows.is_empty() {
        return Err("merge source has no data rows");
    }
    let first_map = source.record_map(0).ok_or("missing record")?;
    let mut out = apply_record(template, &first_map);
    let mut attr_cache = HashMap::<(usize, AttrId), AttrId>::new();
    for row_idx in 1..source.rows.len() {
        let Some(map) = source.record_map(row_idx) else { continue };
        let piece = apply_record(template, &map);
        let at_start = out.blocks.len();
        for (k, blk) in piece.blocks.iter().enumerate() {
            let Block::Para(src_p) = blk;
            let mut p = src_p.clone();
            p.id = out.new_id();
            if k == 0 {
                p.props.page_break_before = Some(true);
            }
            for r in &mut p.runs {
                if let Some(&cached) = attr_cache.get(&(row_idx, r.1)) {
                    r.1 = cached;
                } else {
                    let a = piece.attrs.get(r.1).clone();
                    let interned = out.attrs.intern(a);
                    attr_cache.insert((row_idx, r.1), interned);
                    r.1 = interned;
                }
            }
            p.normalize();
            out.blocks.insert(at_start + k, Block::Para(p));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use officina_core::history::Op;

    #[test]
    fn csv_parser_handles_quotes_bom_and_bounds() {
        let raw = b"\xEF\xBB\xBFName,City,Note\r\n\"Smith, Alice\",Pune,\"Line \"\"A\"\"\"\r\nBob,Tokyo,OK\r\n";
        let src = MergeSource::from_csv_bytes(raw, "people.csv").unwrap();
        assert_eq!(src.headers, vec!["Name", "City", "Note"]);
        assert_eq!(src.rows.len(), 2);
        assert_eq!(src.rows[0], vec!["Smith, Alice", "Pune", "Line \"A\""]);
        assert_eq!(src.rows[1], vec!["Bob", "Tokyo", "OK"]);
    }

    #[test]
    fn mail_merge_preview_and_finish_to_one_doc() {
        use crate::model::CharAttrs;
        let mut d = TextDoc::new();
        d.blocks.remove(0);
        d.push_para("Hello ", 0, vec![]);
        let bold = d.attrs.intern(CharAttrs { bold: Some(true), ..Default::default() });
        for op in d.insert_merge_field_ops(0, 6, "Name", bold) {
            op.apply(&mut d);
        }
        assert_eq!(d.merge_fields_present(), vec!["Name"]);
        assert_eq!(d.merge_field_text("Name"), "«Name»");
        let src = MergeSource::from_rows(
            "test",
            vec!["Name".into()],
            vec![vec!["Alice".into()], vec!["Bob".into()]],
        )
        .unwrap();
        d.merge_preview = src.record_map(0);
        assert_eq!(d.merge_field_text("Name"), "Alice");
        let merged = merge_to_one_doc(&d, &src).unwrap();
        assert_eq!(merged.blocks.len(), 2);
        assert_eq!(merged.para(0).unwrap().text, "Hello Alice");
        assert!(merged.attrs.get(merged.para(0).unwrap().attr_at(6)).bold == Some(true));
        assert_eq!(merged.para(1).unwrap().text, "Hello Bob");
        assert_eq!(merged.para(1).unwrap().props.page_break_before, Some(true));
    }
}
