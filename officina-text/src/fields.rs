//! Fields: values shown in the text and worked out from the rest of the
//! document after pagination (§7.4): page and text references to a paragraph,
//! and the table of contents built from them.
//!
//! A field is one U+FFFC with [`CharAttrs::field`] set, showing a label the way
//! a note anchor shows its number. What it shows lives in
//! [`TextDoc::field_values`], derived and never saved. When pagination is done,
//! [`resolve`] works every field out again and returns the paragraphs whose
//! fields now show something else; the editor lays those out again and
//! paginates once more, at most [`MAX_ROUNDS`] times (a page number that moves
//! its own paragraph onto another page can't loop forever).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use crate::lists::Numbering;
use crate::model::{AttrId, BibSource, BibStyle, Block, BlockId, CaptionKind, Caps, CharAttrs, Field, IndexEntry, Leader, NoteId, NoteKind, NoteRestart, Para, ParaProps, SourceId, StyleId, TabAlign, TabStop, TextDoc, TocOptions, TocStyle, MAX_INDEX_ENTRIES, MAX_INDEX_REFS_PER_ENTRY, MAX_REF_TEXT, OBJECT_CHAR};
use crate::ops::TextOp;
use crate::paginate::Page;

/// Rounds of resolve-and-repaginate after an edit before fields stay as they are.
pub const MAX_ROUNDS: u32 = 3;

/// Most entries a table of contents gets.
pub const MAX_TOC_ENTRIES: usize = 10_000;

/// Each TOC level's extra start indent, twips.
pub const TOC_INDENT: i32 = 360;

impl TextDoc {
    pub fn caption_number(&self, id: BlockId, at: u32) -> String {
        self.blocks.caption_number(&self.attrs, id, at).map_or_else(|| "?".into(), |n| n.to_string())
    }

    /// What field `f` shows: its value as last worked out, or, before that, a
    /// text/number/note reference's live value and "?" for a page.
    pub fn field_text(&self, f: Field) -> String {
        if let Some(v) = self.field_values.get(&f) {
            return v.to_string();
        }
        match f {
            Field::TextRef(b) => self.index_of(b).and_then(|i| self.para(i)).map_or_else(|| "?".to_string(), |p| self.ref_text(p)),
            Field::NumRef(b) => self
                .index_of(b)
                .and_then(|i| Numbering::build(self).label(i).map(|s| s.to_string()).or_else(|| self.para(i).map(|p| self.ref_text(p))))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "?".to_string()),
            Field::NoteRef(id) => {
                let l = self.note_label(id);
                if l.is_empty() { "?".to_string() } else { l }
            }
            Field::Citation(sid) => {
                let Some(src) = self.sources.get(sid) else { return "[?]".to_string() };
                let order = (self.settings.bib_style == BibStyle::Ieee).then(|| citation_order(self).get(&sid).copied()).flatten();
                format_citation(src, self.settings.bib_style, order)
            }
            Field::PageRef(_) => "?".to_string(),
        }
    }

    /// Index of the block with id `id` (a scan; fields resolve with a map).
    pub fn index_of(&self, id: BlockId) -> Option<usize> {
        self.blocks.iter().position(|b| b.id() == id)
    }

    /// A paragraph's text as a reference shows it: what is on the page (no
    /// tombstones, pictures, anchors or fields), trimmed, at most
    /// [`MAX_REF_TEXT`] chars.
    pub fn ref_text(&self, p: &Para) -> String {
        let text = self.caption_text(p);
        match text.char_indices().nth(MAX_REF_TEXT) {
            Some((i, _)) => format!("{}…", text[..i].trim_end()),
            None => text,
        }
    }

    pub fn caption_text(&self, p: &Para) -> String {
        let mut s = String::new();
        for (a, b, at) in p.spans() {
            let x = self.attrs.get(at);
            let t = &p.text[a as usize..b as usize];
            if x.deleted.is_some() || x.conflict.is_some() {
                continue;
            }
            for (off, ch) in t.char_indices() {
                if ch == OBJECT_CHAR {
                    if x.sequence.is_some() {
                        s.push_str(&self.caption_number(p.id, a + off as u32));
                    }
                    continue;
                }
                s.push(if ch == '\t' || ch == '\u{2028}' { ' ' } else { ch });
            }
        }
        s.trim().to_string()
    }

    fn caption_kinds(&self, p: &Para) -> [bool; 3] {
        let mut found = [false; 3];
        if p.props.figure_list.is_some() || p.props.toc.is_some() || p.props.index_list.is_some() || p.props.bib_list || !p.text.contains(OBJECT_CHAR) {
            return found;
        }
        for (start, end, attr) in p.spans() {
            let a = self.attrs.get(attr);
            if let Some(kind) = a.sequence.filter(|_| a.deleted.is_none() && a.conflict.is_none()) {
                found[kind as usize] |= p.text[start as usize..end as usize].contains(OBJECT_CHAR);
            }
        }
        found
    }

    /// The caption a generated entry's page field links to.
    pub fn figure_list_target(&self, p: &Para) -> Option<BlockId> {
        p.props.figure_list?;
        self.fields_in(p).into_iter().find_map(|(_, f)| match f {
            Field::PageRef(target) => Some(target),
            _ => None,
        })
    }

    /// The heading or caption paragraph a TOC or caption-list entry jumps to.
    pub fn toc_target(&self, p: &Para) -> Option<BlockId> {
        if p.props.toc.is_none() && p.props.figure_list.is_none() {
            return None;
        }
        for (_, f) in self.fields_in(p) {
            let target = f.target();
            if self.index_of(target).is_some() {
                return Some(target);
            }
        }
        for &(_, attr) in &p.runs {
            if let Some(name) = self.attrs.get(attr).link.as_deref().and_then(|u| u.strip_prefix('#')) {
                if let Some(bm) = self.bookmarks.get(name) {
                    if self.index_of(bm.block).is_some() {
                        return Some(bm.block);
                    }
                }
            }
        }
        let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
        let raw = p.text.split('\t').next().unwrap_or(&p.text);
        let title = norm(raw.trim());
        if title.is_empty() {
            return None;
        }
        if let Some(kind) = p.props.figure_list {
            return self.blocks.iter().filter_map(|b| b.as_para()).find(|q| {
                self.caption_kinds(q)[kind as usize] && norm(&self.caption_text(q)) == title
            }).map(|q| q.id);
        }
        let level = p.props.toc?;
        let mut fallback = None;
        for b in self.blocks.iter() {
            let Some(q) = b.as_para() else { continue };
            if q.props.toc.is_some() || q.props.figure_list.is_some() || q.props.index_list.is_some() || q.props.bib_list || q.props.cell.is_some() {
                continue;
            }
            let Some(ql) = self.styles.para_format(q.style, &q.props).0.outline_level else { continue };
            if norm(&self.ref_text(q)) == title {
                if ql == level {
                    return Some(q.id);
                }
                fallback.get_or_insert(q.id);
            }
        }
        fallback
    }

    /// The fields in paragraph `p`: (byte, field).
    pub fn fields_in(&self, p: &Para) -> Vec<(u32, Field)> {
        if !p.text.contains(OBJECT_CHAR) {
            return Vec::new();
        }
        let mut v = Vec::new();
        for (at, ch) in p.text.char_indices() {
            if ch == OBJECT_CHAR {
                let x = self.attrs.get(p.attr_at(at as u32));
                if let (Some(f), None) = (x.field, x.deleted) {
                    v.push((at as u32, f));
                }
            }
        }
        v
    }
}

/// Works every field (and per-page note numbering) out against `pages`
/// (complete) and stores the values; returns the blocks, in order, whose
/// fields or note anchors now show something else.
pub fn resolve(doc: &mut TextDoc, pages: &[Page]) -> Vec<usize> {
    let mut changed = Vec::new();
    // Per-page note numbering when any footnote/endnote uses `NoteRestart::Page`.
    let has_page_restart = !doc.notes.is_empty()
        && (doc.settings.notes.footnote.restart == NoteRestart::Page
            || doc.settings.notes.endnote.restart == NoteRestart::Page
            || doc.blocks.iter().filter_map(|b| b.as_para()).any(|p| {
                p.props.section.and_then(|s| s.notes).is_some_and(|n| n.footnote.restart == NoteRestart::Page || n.endnote.restart == NoteRestart::Page)
            }));
    let mut new_page_notes: HashMap<NoteId, u32> = HashMap::new();
    if has_page_restart && !pages.is_empty() {
        let mut seen: HashSet<NoteId> = HashSet::new();
        for pg in pages {
            let opts = doc.note_options_at(pg.start.block);
            let mut foot = opts.footnote.start.saturating_sub(1);
            let mut end = opts.endnote.start.saturating_sub(1);
            let mut cur_opts = opts;
            // Collect footnotes anchored on this page in order.
            for ns in &pg.notes {
                if ns.para == 0 && ns.lines.start == 0 && seen.insert(ns.note) {
                    if let Some(note) = doc.notes.get(ns.note) {
                        if note.kind == NoteKind::Foot && cur_opts.footnote.restart == NoteRestart::Page {
                            foot = foot.saturating_add(1);
                            new_page_notes.insert(ns.note, foot);
                        }
                    }
                }
            }
            for s in &pg.slices {
                let Some(p) = doc.para(s.block) else { continue };
                if s.lines.start == 0 && p.props.cell.is_none() {
                    if let Some(sec) = p.props.section {
                        cur_opts = sec.notes.unwrap_or(doc.settings.notes).bounded();
                        if cur_opts.footnote.restart == NoteRestart::Page {
                            foot = cur_opts.footnote.start.saturating_sub(1);
                        }
                        if cur_opts.endnote.restart == NoteRestart::Page {
                            end = cur_opts.endnote.start.saturating_sub(1);
                        }
                    }
                }
                if s.lines.start != 0 || !p.text.contains(OBJECT_CHAR) {
                    continue;
                }
                for (off, ch) in p.text.char_indices() {
                    if ch != OBJECT_CHAR {
                        continue;
                    }
                    if let Some(id) = doc.attrs.get(p.attr_at(off as u32)).note {
                        if !seen.insert(id) {
                            continue;
                        }
                        if let Some(note) = doc.notes.get(id) {
                            match note.kind {
                                NoteKind::Foot if cur_opts.footnote.restart == NoteRestart::Page => {
                                    foot = foot.saturating_add(1);
                                    new_page_notes.insert(id, foot);
                                }
                                NoteKind::End if cur_opts.endnote.restart == NoteRestart::Page => {
                                    end = end.saturating_add(1);
                                    new_page_notes.insert(id, end);
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
    }
    if new_page_notes != doc.page_note_numbers {
        for &id in doc.page_note_numbers.keys().chain(new_page_notes.keys()) {
            if doc.page_note_numbers.get(&id) != new_page_notes.get(&id) {
                if let Some((b, _)) = doc.anchor_of(id) {
                    changed.push(b);
                }
            }
        }
        doc.page_note_numbers = new_page_notes;
    }

    let mut sequences = HashMap::new();
    // Which blocks hold fields, and what they refer to.
    let mut holders: Vec<(usize, Vec<Field>)> = Vec::new();
    let mut wanted: HashSet<BlockId> = HashSet::new();
    let mut need_numbering = false;
    let mut need_citations = false;
    for (i, b) in doc.blocks.iter().enumerate() {
        let Some(p) = b.as_para() else { continue };
        let mut renumbered = false;
        for (start, end, attr) in p.spans() {
            if doc.attrs.get(attr).sequence.is_none() { continue; }
            for (offset, _) in p.text[start as usize..end as usize].match_indices(OBJECT_CHAR) {
                let key = (p.id, start + offset as u32);
                if let Some(n) = doc.blocks.caption_number(&doc.attrs, key.0, key.1) {
                    renumbered |= doc.sequence_values.get(&key) != Some(&n);
                    sequences.insert(key, n);
                }
            }
        }
        if renumbered { changed.push(i); }
        let f: Vec<Field> = doc.fields_in(p).into_iter().map(|x| x.1).collect();
        if !f.is_empty() {
            for &field in &f {
                if let Some(bt) = field.block_target() {
                    wanted.insert(bt);
                }
                if matches!(field, Field::NumRef(_)) {
                    need_numbering = true;
                }
                if matches!(field, Field::Citation(_)) {
                    need_citations = true;
                }
            }
            holders.push((i, f));
        }
    }
    doc.sequence_values = sequences;
    if holders.is_empty() {
        doc.field_values.clear();
        changed.sort_unstable();
        changed.dedup();
        return changed;
    }
    let mut at: HashMap<BlockId, usize> = HashMap::new();
    for (i, b) in doc.blocks.iter().enumerate() {
        if wanted.contains(&b.id()) {
            at.insert(b.id(), i);
        }
    }
    let numbering = need_numbering.then(|| Numbering::build(doc));
    let cite_order = need_citations.then(|| citation_order(doc));
    let page_of = |i: usize| pages.partition_point(|p| p.start.block < i || (p.start.block == i && p.start.line == 0)).saturating_sub(1);
    let mut values: HashMap<Field, Arc<str>> = HashMap::new();
    for (i, fs) in &holders {
        let mut differs = false;
        for &f in fs {
            if !values.contains_key(&f) {
                let v: Arc<str> = match f {
                    Field::PageRef(b) => at.get(&b).map_or_else(|| "?".into(), |&k| (page_of(k) + 1).to_string().into()),
                    Field::TextRef(b) => at.get(&b).and_then(|&k| doc.para(k)).map_or_else(|| "?".into(), |p| doc.ref_text(p).into()),
                    Field::NumRef(b) => at
                        .get(&b)
                        .and_then(|&k| {
                            numbering
                                .as_ref()
                                .and_then(|n| n.label(k).map(|s| s.to_string()))
                                .or_else(|| doc.para(k).map(|p| doc.ref_text(p)))
                        })
                        .filter(|s| !s.is_empty())
                        .map_or_else(|| "?".into(), Into::into),
                    Field::NoteRef(id) => {
                        let l = doc.note_label(id);
                        if l.is_empty() { "?".into() } else { l.into() }
                    }
                    Field::Citation(sid) => match doc.sources.get(sid) {
                        Some(src) => format_citation(src, doc.settings.bib_style, cite_order.as_ref().and_then(|m| m.get(&sid).copied())).into(),
                        None => "[?]".into(),
                    },
                };
                values.insert(f, v);
            }
            differs |= doc.field_text(f) != *values[&f];
        }
        if differs {
            changed.push(*i);
        }
    }
    doc.field_values = values;
    changed.sort_unstable();
    changed.dedup();
    changed
}

/// Readers: a field read before its bookmark is known refers to name `k` of
/// their list as target `UNBOUND | k`, until [`bind`].
pub const UNBOUND: BlockId = 1 << 63;

/// Readers: an unbound note reference (`Field::NoteRef(UNBOUND_NOTE | k)`)
/// before `note_marks` are bound via [`bind_notes`].
pub const UNBOUND_NOTE: NoteId = 1 << 31;

/// Readers: points each unbound field at the paragraph its bookmark name
/// marks (`marks`: name → paragraph id) and keeps what the file showed for it
/// (`shown`, by the unbound field) as its value until pagination works it
/// out. A field whose bookmark the file doesn't have becomes the text it
/// showed. Returns how many became text.
pub fn bind(doc: &mut TextDoc, names: &[String], marks: &HashMap<String, BlockId>, shown: &HashMap<Field, String>) -> usize {
    bind_with_notes(doc, names, marks, &HashMap::new(), shown)
}

/// Like [`bind`], also binding `Field::NoteRef(UNBOUND_NOTE | k)` against
/// `note_marks` (bookmark/note id → `NoteId`).
pub fn bind_with_notes(doc: &mut TextDoc, names: &[String], marks: &HashMap<String, BlockId>, note_marks: &HashMap<String, NoteId>, shown: &HashMap<Field, String>) -> usize {
    let is_unbound = |f: Field| match f {
        Field::PageRef(t) | Field::TextRef(t) | Field::NumRef(t) => t & UNBOUND != 0,
        Field::NoteRef(n) => n & UNBOUND_NOTE != 0,
        Field::Citation(_) => false,
    };
    let rebind = |f: Field| -> Option<Field> {
        if !is_unbound(f) {
            return Some(f);
        }
        match f {
            Field::PageRef(t) => {
                let id = *names.get((t & !UNBOUND) as usize).and_then(|n| marks.get(n))?;
                Some(Field::PageRef(id))
            }
            Field::TextRef(t) => {
                let id = *names.get((t & !UNBOUND) as usize).and_then(|n| marks.get(n))?;
                Some(Field::TextRef(id))
            }
            Field::NumRef(t) => {
                let id = *names.get((t & !UNBOUND) as usize).and_then(|n| marks.get(n))?;
                Some(Field::NumRef(id))
            }
            Field::NoteRef(n) => {
                let id = *names.get((n & !UNBOUND_NOTE) as usize).and_then(|name| note_marks.get(name))?;
                Some(Field::NoteRef(id))
            }
            Field::Citation(_) => Some(f),
        }
    };
    let mut lost = 0;
    let mut map: HashMap<AttrId, (AttrId, Option<Field>, Option<Field>)> = HashMap::new();
    for i in 0..doc.blocks.len() {
        let Some(p) = doc.para(i) else { continue };
        if !p.runs.iter().any(|r| doc.attrs.get(r.1).field.is_some_and(is_unbound)) {
            continue;
        }
        let p = p.clone();
        let mut text = String::new();
        let mut runs: Vec<(u32, AttrId)> = Vec::new();
        for (s, e, a) in p.spans() {
            let (na, was, now) = *map.entry(a).or_insert_with(|| {
                let x = doc.attrs.get(a).clone();
                match x.field {
                    Some(f) if is_unbound(f) => {
                        let now = rebind(f);
                        let mut y = x.clone();
                        y.field = now;
                        (doc.attrs.intern(y), Some(f), now)
                    }
                    _ => (a, None, None),
                }
            });
            let push = |t: &str, text: &mut String, runs: &mut Vec<(u32, AttrId)>| {
                if t.is_empty() {
                    return;
                }
                if runs.last().map(|r| r.1) != Some(na) {
                    runs.push((text.len() as u32, na));
                }
                text.push_str(t);
            };
            let t = &p.text[s as usize..e as usize];
            match (was, now) {
                (Some(f), None) => {
                    // No bookmark: what the file showed, as text.
                    for ch in t.chars() {
                        if ch == OBJECT_CHAR {
                            lost += 1;
                            push(shown.get(&f).map_or("", |v| v.as_str()), &mut text, &mut runs);
                        } else {
                            push(ch.encode_utf8(&mut [0; 4]), &mut text, &mut runs);
                        }
                    }
                }
                _ => push(t, &mut text, &mut runs),
            }
            if let (Some(f), Some(g)) = (was, now) {
                if let Some(v) = shown.get(&f).filter(|v| !v.trim().is_empty()) {
                    doc.field_values.insert(g, v.trim().chars().take(MAX_REF_TEXT).collect::<String>().into());
                }
            }
        }
        if runs.is_empty() {
            // An empty cached result leaves the field's typing format.
            let mut typing = doc.attrs.get(p.attr_at(0)).clone();
            typing.field = None;
            runs.push((0, doc.attrs.intern(typing)));
        }
        doc.blocks.update(i, |b| {
            if let Some(q) = b.as_para_mut() {
                if text.is_empty() {
                    q.props.toc = None;
                    q.props.figure_list = None;
                }
                q.text = text;
                q.runs = runs;
                q.normalize();
            }
        });
    }
    lost
}

/// Readers: a contents entry that came with its page number as text (a
/// producer that flattened the field) gets a page reference again, to the
/// heading with the entry's text: the next such heading after the last one
/// matched, so repeated titles pair in order. Returns how many were linked.
pub fn relink_toc(doc: &mut TextDoc) -> usize {
    let mut heads: Vec<(BlockId, String)> = Vec::new();
    let mut captions = HashMap::new();
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    for b in doc.blocks.iter() {
        let Some(p) = b.as_para() else { continue };
        let kinds = doc.caption_kinds(p);
        if kinds.contains(&true) {
            let title = norm(&doc.caption_text(p));
            for kind in CaptionKind::ALL.into_iter().filter(|&k| kinds[k as usize]) {
                captions.entry((kind, title.clone())).or_insert(p.id);
            }
        }
        if p.props.toc.is_none() && p.props.figure_list.is_none() && p.props.cell.is_none() && doc.styles.para_format(p.style, &p.props).0.outline_level.is_some() {
            heads.push((p.id, doc.ref_text(p)));
        }
    }
    let mut from = 0;
    let mut n = 0;
    for i in 0..doc.blocks.len() {
        let Some(p) = doc.para(i) else { continue };
        if (p.props.toc.is_none() && p.props.figure_list.is_none()) || p.text.contains(OBJECT_CHAR) {
            continue;
        }
        let Some(tab) = p.text.rfind('\t') else { continue };
        let num = p.text[tab + 1..].trim();
        if num.is_empty() || num.chars().count() > 12 || num.contains(char::is_whitespace) {
            continue;
        }
        let title = norm(p.text[..tab].trim());
        let target = if let Some(kind) = p.props.figure_list {
            let Some(&id) = captions.get(&(kind, title)) else { continue };
            id
        } else {
            let Some(k) = (from..heads.len()).chain(0..from).find(|&k| norm(&heads[k].1) == title) else { continue };
            from = k + 1;
            heads[k].0
        };
        let num = num.to_string();
        let at = (tab + 1) as u32;
        let mut a = doc.attrs.get(p.attr_at(at)).clone();
        a.field = Some(Field::PageRef(target));
        let fa = doc.attrs.intern(a);
        doc.blocks.update(i, |b| {
            if let Some(q) = b.as_para_mut() {
                q.text.truncate(at as usize);
                q.runs.retain(|r| r.0 < at);
                q.runs.push((at, fa));
                q.text.push(OBJECT_CHAR);
                q.normalize();
            }
        });
        doc.field_values.entry(Field::PageRef(target)).or_insert_with(|| num.as_str().into());
        n += 1;
    }
    n
}

/// Readers: infer `doc.settings.toc` style and leader from the document's
/// generated TOC entries (preserving `max_level` and `show_page_numbers`
/// already parsed from TOC field switches or ODF index source attributes).
pub fn infer_toc_options(doc: &mut TextDoc) {
    let Some((first, end)) = toc_range(doc, None) else { return };
    let (leader, style) = {
        let entries: Vec<&Para> = (first..end).filter_map(|i| doc.para(i)).collect();
        if entries.is_empty() {
            return;
        }
        let leader = if doc.settings.toc.show_page_numbers {
            entries.iter().find_map(|p| {
                let pf = doc.styles.para_format(p.style, &p.props).0;
                pf.tabs.iter().rev().find(|t| t.align == TabAlign::End).map(|t| t.leader)
            })
        } else {
            None
        };
        let style = entries
            .iter()
            .copied()
            .find(|p| p.props.toc == Some(1))
            .or_else(|| entries.first().copied())
            .map(|p| {
                let (pf, base_cf) = doc.styles.para_format(p.style, &p.props);
                let cf = doc.styles.char_format(&base_cf, doc.attrs.get(p.attr_at(0)));
                let level = p.props.toc.unwrap_or(1);
                if cf.bold && cf.color == 0x1F4E79 {
                    TocStyle::Modern
                } else if (level <= 1 && cf.bold && cf.caps == Caps::Small) || (level >= 2 && cf.italic && pf.space_after == 60) {
                    TocStyle::Formal
                } else if pf.space_after == 20 && ((level <= 1 && pf.space_before == 80) || (level >= 2 && pf.indent_start == 240 * (level as i32 - 1))) {
                    TocStyle::Simple
                } else {
                    TocStyle::Classic
                }
            });
        (leader, style)
    };
    if let Some(l) = leader {
        doc.settings.toc.leader = l;
    }
    if let Some(s) = style {
        doc.settings.toc.style = s;
    }
}

/// Category of selectable cross-reference target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum XrefKind {
    Heading,
    Bookmark,
    Caption,
    NumberedItem,
    Footnote,
    Endnote,
}

impl XrefKind {
    pub const ALL: [XrefKind; 6] = [
        XrefKind::Heading,
        XrefKind::Bookmark,
        XrefKind::Caption,
        XrefKind::NumberedItem,
        XrefKind::Footnote,
        XrefKind::Endnote,
    ];

    pub fn name(self) -> &'static str {
        match self {
            XrefKind::Heading => "Headings",
            XrefKind::Bookmark => "Bookmarks",
            XrefKind::Caption => "Captions",
            XrefKind::NumberedItem => "Numbered Items",
            XrefKind::Footnote => "Footnotes",
            XrefKind::Endnote => "Endnotes",
        }
    }
}

/// One selectable cross-reference target for the Cross-reference… bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XrefTarget {
    pub kind: XrefKind,
    pub block: BlockId,
    pub note: Option<NoteId>,
    pub level: u8,
    pub label: String,
}

/// Lists all cross-reference targets of `kind` in `doc` (bounded by [`MAX_TOC_ENTRIES`]).
pub fn xref_targets(doc: &TextDoc, kind: XrefKind) -> Vec<XrefTarget> {
    let mut out = Vec::new();
    match kind {
        XrefKind::Heading => {
            for e in toc_entries(doc, 9) {
                out.push(XrefTarget { kind, block: e.target, note: None, level: e.level, label: e.text });
            }
        }
        XrefKind::Bookmark => {
            for (name, bi, _) in doc.live_bookmarks().into_iter().take(MAX_TOC_ENTRIES) {
                let Some(p) = doc.para(bi) else { continue };
                let snippet = doc.ref_text(p);
                let label = if snippet.is_empty() { name.to_string() } else { format!("{name}: {snippet}") };
                out.push(XrefTarget { kind, block: p.id, note: None, level: 1, label });
            }
        }
        XrefKind::Caption => {
            for b in doc.blocks.iter() {
                let Some(p) = b.as_para() else { continue };
                if doc.caption_kinds(p).contains(&true) {
                    let label = doc.ref_text(p);
                    if !label.is_empty() {
                        out.push(XrefTarget { kind, block: p.id, note: None, level: 1, label });
                        if out.len() == MAX_TOC_ENTRIES {
                            break;
                        }
                    }
                }
            }
        }
        XrefKind::NumberedItem => {
            let num = Numbering::build(doc);
            for (i, b) in doc.blocks.iter().enumerate() {
                let Some(p) = b.as_para() else { continue };
                if p.props.toc.is_some() || p.props.figure_list.is_some() || p.props.index_list.is_some() || p.props.bib_list {
                    continue;
                }
                let Some(list) = doc.styles.para_format(p.style, &p.props).0.list.filter(|l| l.kind == crate::model::ListKind::Numbered) else { continue };
                let prefix = num.label(i).unwrap_or_default();
                let body = doc.ref_text(p);
                let label = if prefix.is_empty() { body } else if body.is_empty() { prefix } else { format!("{prefix} {body}") };
                if !label.is_empty() {
                    out.push(XrefTarget { kind, block: p.id, note: None, level: list.level.saturating_add(1).min(9), label });
                    if out.len() == MAX_TOC_ENTRIES {
                        break;
                    }
                }
            }
        }
        XrefKind::Footnote | XrefKind::Endnote => {
            let want = if kind == XrefKind::Footnote { NoteKind::Foot } else { NoteKind::End };
            let nums = doc.note_numbers();
            let mut seen = HashSet::new();
            for b in doc.blocks.iter() {
                let Some(p) = b.as_para() else { continue };
                if !p.text.contains(OBJECT_CHAR) {
                    continue;
                }
                for (off, ch) in p.text.char_indices() {
                    if ch != OBJECT_CHAR {
                        continue;
                    }
                    let Some(nid) = doc.attrs.get(p.attr_at(off as u32)).note else { continue };
                    if !seen.insert(nid) || nums.get(&nid).map(|x| x.0) != Some(want) {
                        continue;
                    }
                    let mark = doc.note_label(nid);
                    let body = doc.notes.get(nid).and_then(|n| n.paras.first()).map(|np| doc.ref_text(np)).unwrap_or_default();
                    let label = if body.is_empty() { format!("[{mark}]") } else { format!("[{mark}] {body}") };
                    out.push(XrefTarget { kind, block: p.id, note: Some(nid), level: 1, label });
                    if out.len() == MAX_TOC_ENTRIES {
                        return out;
                    }
                }
            }
        }
    }
    out
}

/// One entry of a table of contents: heading level, text, heading id.
#[derive(Debug, Clone, PartialEq)]
pub struct TocEntry {
    pub level: u8,
    pub text: String,
    pub target: BlockId,
}

/// The headings a table of contents lists (levels 1..=`max_level`), in order,
/// leaving out its own entries and empty headings.
pub fn toc_entries(doc: &TextDoc, max_level: u8) -> Vec<TocEntry> {
    let mut v = Vec::new();
    for b in doc.blocks.iter() {
        let Some(p) = b.as_para() else { continue };
        if p.props.toc.is_some() || p.props.figure_list.is_some() || p.props.index_list.is_some() || p.props.bib_list || p.props.cell.is_some() {
            continue;
        }
        let Some(level) = doc.styles.para_format(p.style, &p.props).0.outline_level.filter(|l| *l <= max_level) else { continue };
        let text = doc.ref_text(p);
        if text.is_empty() {
            continue;
        }
        v.push(TocEntry { level, text, target: p.id });
        if v.len() == MAX_TOC_ENTRIES {
            break;
        }
    }
    v
}

/// The table of contents' blocks: `first..end`, the run of entries holding
/// block `near` or, if none does, the first run in the document.
pub fn toc_range(doc: &TextDoc, near: Option<usize>) -> Option<(usize, usize)> {
    index_range(doc, near, None)
}

pub fn index_range(doc: &TextDoc, near: Option<usize>, figures: Option<CaptionKind>) -> Option<(usize, usize)> {
    let is = |i: usize| doc.para(i).is_some_and(|p| match figures {
        Some(k) => p.props.figure_list == Some(k),
        None => p.props.toc.is_some(),
    });
    let n = doc.blocks.len();
    let start = match near.filter(|&i| is(i)) {
        Some(mut i) => {
            while i > 0 && is(i - 1) {
                i -= 1;
            }
            i
        }
        None => (0..n).find(|&i| is(i))?,
    };
    let mut end = start;
    while end < n && is(end) {
        end += 1;
    }
    Some((start, end))
}

/// The paragraph props of a level-`level` entry, for a column `width` twips wide.
pub fn entry_props(level: u8, width: i32) -> ParaProps {
    toc_entry_props(level, width, TocOptions::default())
}

/// The paragraph props of a level-`level` TOC entry under `opts`.
pub fn toc_entry_props(level: u8, width: i32, opts: TocOptions) -> ParaProps {
    let level = level.clamp(1, 9);
    let step = match opts.style {
        TocStyle::Classic | TocStyle::Formal => TOC_INDENT,
        TocStyle::Modern => 280,
        TocStyle::Simple => 240,
    };
    let (space_before, space_after) = match opts.style {
        TocStyle::Classic => (if level == 1 { 120 } else { 0 }, 40),
        TocStyle::Modern => (if level == 1 { 160 } else { 20 }, 60),
        TocStyle::Formal => (if level == 1 { 160 } else { 0 }, 60),
        TocStyle::Simple => (if level == 1 { 80 } else { 0 }, 20),
    };
    ParaProps {
        toc: Some(level),
        indent_start: Some(step * (level as i32 - 1)),
        space_before: Some(space_before),
        space_after: Some(space_after),
        tabs: opts.show_page_numbers.then(|| vec![TabStop { pos: width.max(1), align: TabAlign::End, leader: opts.leader }]),
        // The heading's text ends before its page number.
        indent_end: Some(0),
        ..Default::default()
    }
}

/// Direct character attributes for a level-`level` TOC entry in `style`.
pub fn toc_entry_char_attrs(level: u8, style: TocStyle) -> CharAttrs {
    match style {
        TocStyle::Classic | TocStyle::Simple => CharAttrs::default(),
        TocStyle::Modern => {
            if level <= 1 {
                CharAttrs { bold: Some(true), color: Some(0x1F4E79), ..Default::default() }
            } else {
                CharAttrs { color: Some(0x333333), ..Default::default() }
            }
        }
        TocStyle::Formal => {
            if level <= 1 {
                CharAttrs { bold: Some(true), caps: Some(Caps::Small), ..Default::default() }
            } else {
                CharAttrs { italic: Some(true), ..Default::default() }
            }
        }
    }
}

/// The paragraphs of a table of contents for `entries`: heading text, a
/// tab, a page reference. `ids` gives each entry's block id (reused ids
/// where an update keeps them); `attr` is the text's attributes.
pub fn entry_blocks(doc: &mut TextDoc, entries: &[TocEntry], ids: &mut dyn FnMut(&mut TextDoc) -> BlockId, style: StyleId, attr: AttrId, width: i32) -> Vec<Block> {
    entry_blocks_with(doc, entries, ids, style, attr, width, TocOptions::default())
}

/// Like [`entry_blocks`], applying `opts` (style, leader, page numbers).
pub fn entry_blocks_with(doc: &mut TextDoc, entries: &[TocEntry], ids: &mut dyn FnMut(&mut TextDoc) -> BlockId, style: StyleId, base_attr: AttrId, width: i32, opts: TocOptions) -> Vec<Block> {
    let mut out = Vec::with_capacity(entries.len());
    let base = doc.attrs.get(base_attr).clone();
    for e in entries {
        let styled = toc_entry_char_attrs(e.level, opts.style);
        let merged = styled.over(&base);
        let attr = doc.attrs.intern(merged.clone());
        let mut p = if opts.show_page_numbers {
            let mut fa = merged;
            fa.field = Some(Field::PageRef(e.target));
            let fa = doc.attrs.intern(fa);
            let text = format!("{}\t{}", e.text, OBJECT_CHAR);
            let tab = e.text.len() as u32 + 1;
            let mut p = Para::new(ids(doc), &text, style);
            p.runs = vec![(0, attr), (tab, fa)];
            p
        } else {
            let mut p = Para::new(ids(doc), &e.text, style);
            p.runs = vec![(0, attr)];
            p
        };
        p.props = toc_entry_props(e.level, width, opts);
        out.push(Block::Para(p));
    }
    out
}

/// Ops that put a table of contents (headings up to `max_level`) before block
/// `at`, or, if the document has one, that bring it up to date. An empty list
/// means it is already current (or there are no headings to list).
pub fn toc_ops(doc: &mut TextDoc, at: usize, max_level: u8) -> Vec<TextOp> {
    toc_ops_with(doc, at, TocOptions { max_level: max_level.clamp(1, 9), ..TocOptions::default() })
}

/// Like [`toc_ops`], configured by `opts` (depth, style, leader, page numbers).
pub fn toc_ops_with(doc: &mut TextDoc, at: usize, mut opts: TocOptions) -> Vec<TextOp> {
    opts.max_level = opts.max_level.clamp(1, 9);
    let entries = toc_entries(doc, opts.max_level);
    generated_ops(doc, at, &entries, None, opts)
}

pub fn figure_list_ops(doc: &mut TextDoc, at: usize, kind: CaptionKind) -> Vec<TextOp> {
    let mut entries = Vec::new();
    for block in doc.blocks.iter() {
        let Some(p) = block.as_para() else { continue };
        if doc.caption_kinds(p)[kind as usize] {
            entries.push(TocEntry { level: 1, text: doc.caption_text(p), target: p.id });
            if entries.len() == MAX_TOC_ENTRIES { break; }
        }
    }
    generated_ops(doc, at, &entries, Some(kind), TocOptions::default())
}

fn toc_entry_matches(doc: &TextDoc, p: &Para, e: &TocEntry, figures: Option<CaptionKind>, opts: TocOptions) -> bool {
    if figures.is_none() && p.props.toc != Some(e.level) {
        return false;
    }
    if opts.show_page_numbers {
        if doc.fields_in(p).first().map(|x| x.1) != Some(Field::PageRef(e.target)) {
            return false;
        }
        if p.text.strip_suffix(&format!("\t{OBJECT_CHAR}")) != Some(e.text.as_str()) {
            return false;
        }
    } else if !doc.fields_in(p).is_empty() || p.text != e.text {
        return false;
    }
    if figures.is_some() {
        return true;
    }
    let (pf, base_cf) = doc.styles.para_format(p.style, &p.props);
    if opts.show_page_numbers && pf.tabs.last().map_or(Leader::None, |t| t.leader) != opts.leader {
        return false;
    }
    let want_props = toc_entry_props(e.level, 1440, opts);
    if want_props.space_after.is_some_and(|sa| pf.space_after != sa) {
        return false;
    }
    let cf = doc.styles.char_format(&base_cf, doc.attrs.get(p.attr_at(0)));
    let want_ca = toc_entry_char_attrs(e.level, opts.style);
    let want_cf = doc.styles.char_format(&doc.styles.para_format(0, &ParaProps::default()).1, &want_ca);
    cf.bold == want_cf.bold && cf.italic == want_cf.italic && cf.caps == want_cf.caps && cf.color == want_cf.color
}

fn generated_ops(doc: &mut TextDoc, at: usize, entries: &[TocEntry], figures: Option<CaptionKind>, opts: TocOptions) -> Vec<TextOp> {
    let width = (doc.page.width - doc.page.margin_start - doc.page.margin_end).max(1440);
    let existing = index_range(doc, figures.map(|_| at), figures);
    let style = 0;
    let attr = doc.attrs.intern(CharAttrs::default());
    let blocks = |d: &mut TextDoc, ids: &mut dyn FnMut(&mut TextDoc) -> BlockId| {
        let mut blocks = entry_blocks_with(d, entries, ids, style, attr, width, opts);
        if let Some(kind) = figures {
            for b in &mut blocks {
                if let Some(p) = b.as_para_mut() {
                    p.props.toc = None;
                    p.props.figure_list = Some(kind);
                }
            }
        }
        blocks
    };
    match existing {
        Some((first, end)) => {
            // Same entries, same style/leader/options: nothing to do (page numbers are fields).
            let olds: Vec<&Para> = (first..end).filter_map(|i| doc.para(i)).collect();
            let same = olds.len() == entries.len()
                && olds.iter().zip(entries).all(|(p, e)| toc_entry_matches(doc, p, e, figures, opts));
            if same {
                return Vec::new();
            }
            let old_ids: Vec<Option<BlockId>> = if figures.is_some() {
                // A caption entry retains its id when another caption moves ahead of it.
                let mut by_target: HashMap<BlockId, BlockId> = olds.iter().filter_map(|p| {
                    doc.figure_list_target(p).map(|target| (target, p.id))
                }).collect();
                entries.iter().map(|e| by_target.remove(&e.target)).collect()
            } else {
                olds.iter().map(|p| Some(p.id)).collect()
            };
            let mut ids = old_ids.into_iter();
            let blocks = blocks(doc, &mut |d| ids.next().flatten().unwrap_or_else(|| d.new_id()));
            let mut ops = vec![TextOp::Remove { at: first as u32, n: (end - first) as u32 }];
            if !blocks.is_empty() {
                ops.push(TextOp::Insert { at: first as u32, blocks });
            }
            ops
        }
        None => {
            if entries.is_empty() {
                return Vec::new();
            }
            let blocks = blocks(doc, &mut |d| d.new_id());
            vec![TextOp::Insert { at: at.min(doc.blocks.len()) as u32, blocks }]
        }
    }
}

// ---------- Alphabetical Index (XE / INDEX) ----------

/// One marked index entry (`XE` field) located in the document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexMark {
    pub entry: IndexEntry,
    pub block: BlockId,
    pub block_index: usize,
    pub offset: u32,
}

/// One grouped entry inside an alphabetical index letter group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexGroupEntry {
    pub main: String,
    pub sub: Option<String>,
    pub targets: Vec<BlockId>,
}

/// One alphabetical group in a generated index (e.g. `"A"`, `"B"`, `"#"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexGroup {
    pub letter: String,
    pub entries: Vec<IndexGroupEntry>,
}

/// Collects all live `XE` index marks in document order (bounded by [`MAX_INDEX_ENTRIES`]).
pub fn index_marks(doc: &TextDoc) -> Vec<IndexMark> {
    let mut out = Vec::new();
    for (bi, b) in doc.blocks.iter().enumerate() {
        let Some(p) = b.as_para() else { continue };
        if p.props.toc.is_some() || p.props.figure_list.is_some() || p.props.index_list.is_some() || p.props.bib_list || !p.text.contains(OBJECT_CHAR) {
            continue;
        }
        for (off, ch) in p.text.char_indices() {
            if ch != OBJECT_CHAR {
                continue;
            }
            let a = doc.attrs.get(p.attr_at(off as u32));
            if a.deleted.is_some() || a.conflict.is_some() {
                continue;
            }
            if let Some(entry) = &a.index_entry {
                if entry.is_valid() {
                    out.push(IndexMark { entry: entry.clone(), block: p.id, block_index: bi, offset: off as u32 });
                    if out.len() == MAX_INDEX_ENTRIES {
                        return out;
                    }
                }
            }
        }
    }
    out
}

fn index_group_letter(s: &str) -> String {
    match s.chars().find(|c| c.is_alphanumeric()) {
        Some(c) if c.is_alphabetic() => c.to_uppercase().to_string(),
        _ => "#".to_string(),
    }
}

/// Groups live `XE` marks alphabetically with optional page-level deduplication.
pub fn index_groups(doc: &TextDoc, pages: Option<&[Page]>) -> Vec<IndexGroup> {
    let page_of = |bi: usize| -> Option<usize> {
        let pgs = pages?;
        if pgs.is_empty() {
            return None;
        }
        Some(pgs.partition_point(|p| p.start.block < bi || (p.start.block == bi && p.start.line == 0)).saturating_sub(1))
    };
    type SubMap = BTreeMap<(String, String), Vec<(BlockId, usize)>>;
    let mut main_map: BTreeMap<(String, String), (Vec<(BlockId, usize)>, SubMap)> = BTreeMap::new();
    for m in index_marks(doc) {
        let mk = (m.entry.main.to_lowercase(), m.entry.main.to_string());
        let entry = main_map.entry(mk).or_default();
        match &m.entry.sub {
            None => entry.0.push((m.block, m.block_index)),
            Some(sub) => {
                let sk = (sub.to_lowercase(), sub.to_string());
                entry.1.entry(sk).or_default().push((m.block, m.block_index));
            }
        }
    }
    let dedup_targets = |raw: Vec<(BlockId, usize)>| -> Vec<BlockId> {
        let mut seen_blocks: HashSet<BlockId> = HashSet::new();
        let mut seen_pages: HashSet<usize> = HashSet::new();
        let mut out = Vec::new();
        for (bid, bi) in raw {
            if !seen_blocks.insert(bid) {
                continue;
            }
            if let Some(pg) = page_of(bi) {
                if !seen_pages.insert(pg) {
                    continue;
                }
            }
            out.push(bid);
            if out.len() == MAX_INDEX_REFS_PER_ENTRY {
                break;
            }
        }
        out
    };
    let mut groups: Vec<IndexGroup> = Vec::new();
    let mut total = 0usize;
    for ((_, main), (direct, subs)) in main_map {
        if total >= MAX_INDEX_ENTRIES {
            break;
        }
        let letter = index_group_letter(&main);
        if groups.last().is_none_or(|g| g.letter != letter) {
            groups.push(IndexGroup { letter, entries: Vec::new() });
        }
        let Some(g) = groups.last_mut() else { continue };
        let main_targets = dedup_targets(direct);
        g.entries.push(IndexGroupEntry { main: main.clone(), sub: None, targets: main_targets });
        total += 1;
        for ((_, sub), sub_raw) in subs {
            if total >= MAX_INDEX_ENTRIES {
                break;
            }
            let targets = dedup_targets(sub_raw);
            g.entries.push(IndexGroupEntry { main: main.clone(), sub: Some(sub), targets });
            total += 1;
        }
    }
    groups
}

/// The generated alphabetical index's block range (`first..end`), containing `near` or the first run.
pub fn index_list_range(doc: &TextDoc, near: Option<usize>) -> Option<(usize, usize)> {
    let is = |i: usize| doc.para(i).is_some_and(|p| p.props.index_list.is_some());
    let n = doc.blocks.len();
    let start = match near.filter(|&i| is(i)) {
        Some(mut i) => {
            while i > 0 && is(i - 1) {
                i -= 1;
            }
            i
        }
        None => (0..n).find(|&i| is(i))?,
    };
    let mut end = start;
    while end < n && is(end) {
        end += 1;
    }
    Some((start, end))
}

fn index_para_matches(doc: &TextDoc, p: &Para, level: u8, label: &str, targets: &[BlockId]) -> bool {
    if p.props.index_list != Some(level) {
        return false;
    }
    let fields: Vec<Field> = doc.fields_in(p).into_iter().map(|x| x.1).collect();
    if targets.is_empty() {
        return fields.is_empty() && p.text == label;
    }
    let want_fields: Vec<Field> = targets.iter().copied().map(Field::PageRef).collect();
    if fields != want_fields {
        return false;
    }
    let mut want_text = format!("{label}\t");
    for (idx, _) in targets.iter().enumerate() {
        if idx > 0 {
            want_text.push_str(", ");
        }
        want_text.push(OBJECT_CHAR);
    }
    p.text == want_text
}

/// Ops to insert a generated alphabetical index before `at`, or update an existing one.
pub fn index_ops(doc: &mut TextDoc, at: usize) -> Vec<TextOp> {
    index_ops_with(doc, at, None)
}

/// Like [`index_ops`], deduplicating page references that land on the same page in `pages`.
pub fn index_ops_with(doc: &mut TextDoc, at: usize, pages: Option<&[Page]>) -> Vec<TextOp> {
    let groups = index_groups(doc, pages);
    let mut specs: Vec<(u8, String, Vec<BlockId>)> = Vec::new();
    for g in groups {
        specs.push((0, g.letter, Vec::new()));
        for e in g.entries {
            let (lvl, label) = match e.sub {
                Some(s) => (2u8, s),
                None => (1u8, e.main),
            };
            specs.push((lvl, label, e.targets));
        }
    }
    let width = (doc.page.width - doc.page.margin_start - doc.page.margin_end).max(1440);
    let existing = index_list_range(doc, Some(at));
    let base_attr = doc.attrs.intern(CharAttrs::default());
    let bold_attr = doc.attrs.intern(CharAttrs { bold: Some(true), ..Default::default() });
    let build_blocks = |d: &mut TextDoc, ids: &mut dyn FnMut(&mut TextDoc) -> BlockId| -> Vec<Block> {
        let mut blocks = Vec::with_capacity(specs.len());
        for (level, label, targets) in &specs {
            let mut p = if targets.is_empty() {
                let mut q = Para::new(ids(d), label, 0);
                q.runs = vec![(0, if *level == 0 { bold_attr } else { base_attr })];
                q
            } else {
                let mut text = format!("{label}\t");
                let mut runs = vec![(0u32, base_attr)];
                for (i, &target) in targets.iter().enumerate() {
                    if i > 0 {
                        let sep_at = text.len() as u32;
                        runs.push((sep_at, base_attr));
                        text.push_str(", ");
                    }
                    let fa = d.attrs.intern(CharAttrs { field: Some(Field::PageRef(target)), ..Default::default() });
                    let at_off = text.len() as u32;
                    runs.push((at_off, fa));
                    text.push(OBJECT_CHAR);
                }
                let mut q = Para::new(ids(d), &text, 0);
                q.runs = runs;
                q
            };
            p.props = match *level {
                0 => ParaProps { index_list: Some(0), space_before: Some(160), space_after: Some(40), keep_with_next: Some(true), ..Default::default() },
                1 => ParaProps {
                    index_list: Some(1),
                    indent_start: Some(0),
                    indent_end: Some(0),
                    space_after: Some(20),
                    keep_with_next: targets.is_empty().then_some(true),
                    tabs: (!targets.is_empty()).then(|| vec![TabStop { pos: width.max(1), align: TabAlign::End, leader: Leader::Dots }]),
                    ..Default::default()
                },
                _ => ParaProps {
                    index_list: Some(2),
                    indent_start: Some(TOC_INDENT),
                    indent_end: Some(0),
                    space_after: Some(20),
                    tabs: (!targets.is_empty()).then(|| vec![TabStop { pos: width.max(1), align: TabAlign::End, leader: Leader::Dots }]),
                    ..Default::default()
                },
            };
            blocks.push(Block::Para(p));
        }
        blocks
    };
    match existing {
        Some((first, end)) => {
            let olds: Vec<&Para> = (first..end).filter_map(|i| doc.para(i)).collect();
            let same = olds.len() == specs.len()
                && olds.iter().zip(&specs).all(|(p, (lvl, lbl, tgts))| index_para_matches(doc, p, *lvl, lbl, tgts));
            if same {
                return Vec::new();
            }
            let old_ids: Vec<BlockId> = olds.iter().map(|p| p.id).collect();
            let mut ids = old_ids.into_iter();
            let blocks = build_blocks(doc, &mut |d| ids.next().unwrap_or_else(|| d.new_id()));
            let mut ops = vec![TextOp::Remove { at: first as u32, n: (end - first) as u32 }];
            if !blocks.is_empty() {
                ops.push(TextOp::Insert { at: first as u32, blocks });
            }
            ops
        }
        None => {
            if specs.is_empty() {
                return Vec::new();
            }
            let blocks = build_blocks(doc, &mut |d| d.new_id());
            vec![TextOp::Insert { at: at.min(doc.blocks.len()) as u32, blocks }]
        }
    }
}

impl TextDoc {
    /// Target `(block_id, byte_offset)` that a generated alphabetical index entry jumps to.
    pub fn index_target(&self, p: &Para) -> Option<(BlockId, u32)> {
        let lvl = p.props.index_list?;
        if lvl == 0 {
            return None;
        }
        let label = p.text.split('\t').next().unwrap_or(&p.text).trim();
        for (_, f) in self.fields_in(p) {
            if let Field::PageRef(target) = f {
                if let Some(bi) = self.index_of(target) {
                    if let Some(tp) = self.para(bi) {
                        // Prefer the exact offset of the matching XE mark in the target paragraph.
                        let mut first_xe = None;
                        for (off, ch) in tp.text.char_indices() {
                            if ch != OBJECT_CHAR {
                                continue;
                            }
                            let a = self.attrs.get(tp.attr_at(off as u32));
                            if a.deleted.is_some() || a.conflict.is_some() {
                                continue;
                            }
                            if let Some(xe) = &a.index_entry {
                                first_xe.get_or_insert(off as u32);
                                let matched = if lvl == 2 { xe.sub.as_deref() == Some(label) } else { xe.main.as_ref() == label };
                                if matched {
                                    return Some((target, off as u32));
                                }
                            }
                        }
                        return Some((target, first_xe.unwrap_or(0)));
                    }
                }
            }
        }
        // Fallback when page references were flattened on import: match by entry text.
        if label.is_empty() {
            return None;
        }
        let marks = index_marks(self);
        marks
            .into_iter()
            .find(|m| {
                if lvl == 2 {
                    m.entry.sub.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(label))
                } else {
                    m.entry.main.eq_ignore_ascii_case(label)
                }
            })
            .map(|m| (m.block, m.offset))
    }
}

// ---------- Citations & Bibliography (APA / Chicago / IEEE) ----------

/// Parses a semicolon-separated author list into `(last_name, given_names)` pairs.
fn parse_authors(raw: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for part in raw.split(';') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        if let Some((last, given)) = p.split_once(',') {
            let l = last.trim();
            let g = given.trim();
            if !l.is_empty() {
                out.push((l.to_string(), g.to_string()));
            } else if !g.is_empty() {
                out.push((g.to_string(), String::new()));
            }
        } else {
            let words: Vec<&str> = p.split_whitespace().collect();
            if words.len() == 1 {
                out.push((words[0].to_string(), String::new()));
            } else if let Some((&last, rest)) = words.split_last() {
                out.push((last.to_string(), rest.join(" ")));
            }
        }
    }
    out
}

fn author_initials(given: &str) -> String {
    let mut parts = Vec::new();
    for w in given.split_whitespace() {
        if let Some(ch) = w.chars().next() {
            parts.push(format!("{}.", ch.to_uppercase()));
        }
    }
    parts.join(" ")
}

/// 1-based first-appearance order of cited sources in document order (used by IEEE style).
pub fn citation_order(doc: &TextDoc) -> HashMap<SourceId, usize> {
    let mut order = HashMap::new();
    let mut next = 1usize;
    for b in doc.blocks.iter() {
        let Some(p) = b.as_para() else { continue };
        if p.props.bib_list || !p.text.contains(OBJECT_CHAR) {
            continue;
        }
        for (_, f) in doc.fields_in(p) {
            if let Field::Citation(sid) = f {
                if doc.sources.get(sid).is_some() && !order.contains_key(&sid) {
                    order.insert(sid, next);
                    next += 1;
                }
            }
        }
    }
    order
}

/// Formats an inline citation for `source` in `style` (APA, Chicago, or IEEE).
pub fn format_citation(source: &BibSource, style: BibStyle, order: Option<usize>) -> String {
    match style {
        BibStyle::Ieee => format!("[{}]", order.unwrap_or(1)),
        BibStyle::Apa => {
            let authors = parse_authors(&source.author);
            let who = match authors.as_slice() {
                [] => {
                    if !source.title.is_empty() {
                        source.title.to_string()
                    } else {
                        source.tag.to_string()
                    }
                }
                [(a, _)] => a.clone(),
                [(a, _), (b, _)] => format!("{a} & {b}"),
                [(a, _), ..] => format!("{a} et al."),
            };
            let year = if source.year.is_empty() { "n.d." } else { source.year.as_ref() };
            format!("({who}, {year})")
        }
        BibStyle::Chicago => {
            let authors = parse_authors(&source.author);
            let who = match authors.as_slice() {
                [] => {
                    if !source.title.is_empty() {
                        source.title.to_string()
                    } else {
                        source.tag.to_string()
                    }
                }
                [(a, _)] => a.clone(),
                [(a, _), (b, _)] => format!("{a} and {b}"),
                [(a, _), ..] => format!("{a} et al."),
            };
            let year = if source.year.is_empty() { "n.d." } else { source.year.as_ref() };
            format!("({who} {year})")
        }
    }
}

fn format_apa_authors(authors: &[(String, String)]) -> String {
    let one = |(last, given): &(String, String)| -> String {
        let init = author_initials(given);
        if init.is_empty() { last.clone() } else { format!("{last}, {init}") }
    };
    match authors {
        [] => String::new(),
        [a] => one(a),
        [a, b] => format!("{}, & {}", one(a), one(b)),
        [rest @ .., last] => {
            let head: Vec<String> = rest.iter().map(one).collect();
            format!("{}, & {}", head.join(", "), one(last))
        }
    }
}

fn format_chicago_authors(authors: &[(String, String)]) -> String {
    let first = |(last, given): &(String, String)| -> String {
        if given.is_empty() { last.clone() } else { format!("{last}, {given}") }
    };
    let next = |(last, given): &(String, String)| -> String {
        if given.is_empty() { last.clone() } else { format!("{given} {last}") }
    };
    match authors {
        [] => String::new(),
        [a] => first(a),
        [a, b] => format!("{}, and {}", first(a), next(b)),
        [a, mid @ .., last] => {
            let mut parts = vec![first(a)];
            parts.extend(mid.iter().map(next));
            format!("{}, and {}", parts.join(", "), next(last))
        }
    }
}

fn format_ieee_authors(authors: &[(String, String)]) -> String {
    let one = |(last, given): &(String, String)| -> String {
        let init = author_initials(given);
        if init.is_empty() { last.clone() } else { format!("{init} {last}") }
    };
    match authors {
        [] => String::new(),
        [a] => one(a),
        [a, b] => format!("{} and {}", one(a), one(b)),
        [rest @ .., last] => {
            let head: Vec<String> = rest.iter().map(one).collect();
            format!("{}, and {}", head.join(", "), one(last))
        }
    }
}

fn end_period(s: &str) -> String {
    let t = s.trim();
    if t.is_empty() {
        return String::new();
    }
    if t.ends_with('.') || t.ends_with('?') || t.ends_with('!') {
        t.to_string()
    } else {
        format!("{t}.")
    }
}

/// Formats one bibliography entry for `source` under `style` (APA, Chicago, or IEEE).
pub fn format_bib_entry(source: &BibSource, style: BibStyle, order: usize) -> String {
    let authors = parse_authors(&source.author);
    let year = if source.year.is_empty() { "n.d." } else { source.year.as_ref() };
    let title = source.title.trim();
    let journal = source.journal.trim();
    let publisher = source.publisher.trim();
    let url = source.url.trim();
    match style {
        BibStyle::Apa => {
            let who = format_apa_authors(&authors);
            let mut parts: Vec<String> = Vec::new();
            if !who.is_empty() {
                parts.push(format!("{who} ({year})."));
                if !title.is_empty() {
                    parts.push(end_period(title));
                }
            } else {
                let lead = if !title.is_empty() { title } else { source.tag.as_ref() };
                parts.push(format!("{} ({year}).", end_period(lead)));
            }
            if !journal.is_empty() {
                parts.push(end_period(journal));
            }
            if !publisher.is_empty() {
                parts.push(end_period(publisher));
            }
            if !url.is_empty() {
                parts.push(url.to_string());
            }
            parts.join(" ")
        }
        BibStyle::Chicago => {
            let who = format_chicago_authors(&authors);
            let mut parts: Vec<String> = Vec::new();
            if !who.is_empty() {
                parts.push(end_period(&who));
            }
            parts.push(format!("{year}."));
            if !title.is_empty() {
                let quoted = matches!(source.kind, crate::model::SourceKind::Article | crate::model::SourceKind::Conference);
                if quoted {
                    parts.push(format!("\"{}\"", end_period(title)));
                } else {
                    parts.push(end_period(title));
                }
            } else if who.is_empty() {
                parts.push(end_period(&source.tag));
            }
            if !journal.is_empty() {
                parts.push(end_period(journal));
            }
            if !publisher.is_empty() {
                parts.push(end_period(publisher));
            }
            if !url.is_empty() {
                parts.push(end_period(url));
            }
            parts.join(" ")
        }
        BibStyle::Ieee => {
            let who = format_ieee_authors(&authors);
            let mut s = format!("[{order}]");
            let mut has_body = false;
            if !who.is_empty() {
                s.push(' ');
                s.push_str(&who);
                s.push(',');
                has_body = true;
            }
            let quoted = matches!(source.kind, crate::model::SourceKind::Article | crate::model::SourceKind::Conference | crate::model::SourceKind::Web);
            if !title.is_empty() {
                s.push(' ');
                if quoted {
                    s.push_str(&format!("\"{},\"", title.trim_end_matches('.')));
                } else {
                    s.push_str(&end_period(title));
                }
            } else if !has_body {
                s.push(' ');
                s.push_str(&end_period(&source.tag));
            }
            let mut tail: Vec<&str> = Vec::new();
            if !journal.is_empty() {
                tail.push(journal);
            }
            if !publisher.is_empty() {
                tail.push(publisher);
            }
            if !source.year.is_empty() {
                tail.push(source.year.as_ref());
            }
            if !tail.is_empty() {
                s.push(' ');
                s.push_str(&tail.join(", "));
                s.push('.');
            }
            if !url.is_empty() {
                s.push_str(&format!(" Available: {url}"));
            }
            s
        }
    }
}

/// Ordered bibliography entries `(SourceId, formatted_text)` for `doc` under `doc.settings.bib_style`.
pub fn bib_entries(doc: &TextDoc) -> Vec<(SourceId, String)> {
    let mut items: Vec<(SourceId, &BibSource)> = doc.sources.iter().map(|(id, s)| (id, s.as_ref())).collect();
    if items.is_empty() {
        return Vec::new();
    }
    let sort_key = |s: &BibSource| {
        let a = parse_authors(&s.author);
        let first = a.first().map(|(l, g)| format!("{}, {}", l.to_lowercase(), g.to_lowercase())).unwrap_or_default();
        (first, s.year.to_lowercase(), s.title.to_lowercase(), s.tag.to_lowercase())
    };
    match doc.settings.bib_style {
        BibStyle::Ieee => {
            let order = citation_order(doc);
            items.sort_by(|(id_a, a), (id_b, b)| {
                let oa = order.get(id_a).copied().unwrap_or(usize::MAX);
                let ob = order.get(id_b).copied().unwrap_or(usize::MAX);
                oa.cmp(&ob).then_with(|| sort_key(a).cmp(&sort_key(b))).then_with(|| id_a.cmp(id_b))
            });
        }
        BibStyle::Apa | BibStyle::Chicago => {
            items.sort_by(|(id_a, a), (id_b, b)| sort_key(a).cmp(&sort_key(b)).then_with(|| id_a.cmp(id_b)));
        }
    }
    items
        .into_iter()
        .enumerate()
        .map(|(i, (id, src))| (id, format_bib_entry(src, doc.settings.bib_style, i + 1)))
        .collect()
}

/// The generated bibliography's block range (`first..end`), containing `near` or the first run.
pub fn bib_range(doc: &TextDoc, near: Option<usize>) -> Option<(usize, usize)> {
    let is = |i: usize| doc.para(i).is_some_and(|p| p.props.bib_list);
    let n = doc.blocks.len();
    let start = match near.filter(|&i| is(i)) {
        Some(mut i) => {
            while i > 0 && is(i - 1) {
                i -= 1;
            }
            i
        }
        None => (0..n).find(|&i| is(i))?,
    };
    let mut end = start;
    while end < n && is(end) {
        end += 1;
    }
    Some((start, end))
}

/// Finds the generated bibliography block index matching `sid` (for click-to-follow on citations).
pub fn bib_entry_block(doc: &TextDoc, sid: SourceId) -> Option<usize> {
    let (first, end) = bib_range(doc, None)?;
    let entries = bib_entries(doc);
    let pos = entries.iter().position(|&(id, _)| id == sid)?;
    let want_text = &entries[pos].1;
    if let Some(i) = (first..end).find(|&i| doc.para(i).is_some_and(|p| p.text == *want_text)) {
        return Some(i);
    }
    (first + pos < end).then_some(first + pos)
}

/// Ops to insert a generated bibliography before `at`, or update an existing one.
pub fn bib_ops(doc: &mut TextDoc, at: usize) -> Vec<TextOp> {
    let entries = bib_entries(doc);
    let existing = bib_range(doc, Some(at));
    let attr = doc.attrs.intern(CharAttrs::default());
    let build_blocks = |d: &mut TextDoc, ids: &mut dyn FnMut(&mut TextDoc) -> BlockId| -> Vec<Block> {
        let mut out = Vec::with_capacity(entries.len());
        for (_, text) in &entries {
            let mut p = Para::new(ids(d), text, 0);
            p.runs = vec![(0, attr)];
            p.props = ParaProps {
                bib_list: true,
                indent_start: Some(720),
                first_line: Some(-720),
                space_after: Some(120),
                ..Default::default()
            };
            out.push(Block::Para(p));
        }
        out
    };
    match existing {
        Some((first, end)) => {
            let olds: Vec<&Para> = (first..end).filter_map(|i| doc.para(i)).collect();
            let same = olds.len() == entries.len() && olds.iter().zip(&entries).all(|(p, (_, t))| p.props.bib_list && p.text == *t);
            if same {
                return Vec::new();
            }
            let old_ids: Vec<BlockId> = olds.iter().map(|p| p.id).collect();
            let mut ids = old_ids.into_iter();
            let blocks = build_blocks(doc, &mut |d| ids.next().unwrap_or_else(|| d.new_id()));
            let mut ops = vec![TextOp::Remove { at: first as u32, n: (end - first) as u32 }];
            if !blocks.is_empty() {
                ops.push(TextOp::Insert { at: first as u32, blocks });
            }
            ops
        }
        None => {
            if entries.is_empty() {
                return Vec::new();
            }
            let blocks = build_blocks(doc, &mut |d| d.new_id());
            vec![TextOp::Insert { at: at.min(doc.blocks.len()) as u32, blocks }]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{FixedFonts, LayoutCache};
    use crate::paginate::Paginator;
    use officina_core::history::Op;

    /// `n` chapters, each a heading and `body` paragraphs of filler.
    fn book(n: usize, body: usize) -> TextDoc {
        let mut d = TextDoc::new();
        let h1 = d.styles.by_name("Heading 1").unwrap();
        let h2 = d.styles.by_name("Heading 2").unwrap();
        for c in 0..n {
            d.push_para(&format!("Chapter {}", c + 1), h1, vec![]);
            d.push_para(&format!("Part {}.1", c + 1), h2, vec![]);
            for _ in 0..body {
                d.push_para(&"words and more words ".repeat(30), 0, vec![]);
            }
        }
        d
    }

    fn settle(d: &mut TextDoc, p: &mut Paginator, c: &mut LayoutCache) -> u32 {
        let mut rounds = 0;
        loop {
            assert!(p.run(d, c, &FixedFonts, usize::MAX));
            if rounds == MAX_ROUNDS {
                return rounds;
            }
            rounds += 1;
            let ch = resolve(d, p.pages());
            let (Some(&a), Some(&b)) = (ch.first(), ch.last()) else { return rounds };
            p.edit(d, c, &FixedFonts, crate::model::Edit { first: a, last: b + 1, delta: 0 });
        }
    }

    fn run(d: &mut TextDoc, ops: Vec<TextOp>) {
        for op in ops {
            op.apply(d);
        }
    }

    fn shown(d: &TextDoc) -> Vec<String> {
        (0..d.blocks.len()).filter_map(|i| d.para(i)).filter(|p| p.props.toc.is_some()).map(|p| {
            let f = d.fields_in(p);
            format!("{} {}", p.text.split('\t').next().unwrap(), d.field_text(f[0].1))
        }).collect()
    }

    #[test]
    fn caption_ranks_follow_edits_across_leaves_and_invalidate_distant_pages() {
        let mut d = TextDoc::new();
        let figure = d.attrs.intern(CharAttrs { sequence: Some(CaptionKind::Figure), ..Default::default() });
        let table = d.attrs.intern(CharAttrs { sequence: Some(CaptionKind::Table), ..Default::default() });
        for i in 0..=crate::tree::LEAF + 2 {
            d.push_para(&format!("Item {i}"), 0, vec![]);
        }
        let last = d.push_para(&format!("{OBJECT_CHAR}/{OBJECT_CHAR}"), 0, vec![(0, figure), (3, 0), (4, table)]);
        let id = d.para(last).unwrap().id;
        assert_eq!(d.caption_number(id, 0), "1");
        assert_eq!(d.caption_number(id, 4), "1");
        resolve(&mut d, &[]);
        let mut first = Para::new(d.new_id(), &format!("{OBJECT_CHAR} {OBJECT_CHAR}"), 0);
        first.runs = vec![(0, figure)];
        d.blocks.insert(0, Block::Para(first));
        assert_eq!(d.caption_number(id, 0), "3");
        assert_eq!(d.caption_number(id, 4), "1");
        assert_eq!(resolve(&mut d, &[]), [0, last + 1]);
        let moved = d.blocks.remove(0).unwrap();
        d.blocks.insert(d.blocks.len(), moved);
        assert_eq!(d.caption_number(id, 0), "1");
        assert_eq!(d.caption_number(id, 4), "1");
        assert_eq!(d.caption_text(d.para(d.blocks.len() - 1).unwrap()), "2 3");
    }

    #[test]
    fn toc_lists_headings_with_their_pages() {
        let mut d = book(4, 6);
        let ops = toc_ops(&mut d, 0, 3);
        run(&mut d, ops);
        assert_eq!(toc_range(&d, None), Some((0, 8)));
        let (mut c, mut p) = (LayoutCache::default(), Paginator::new(&d));
        settle(&mut d, &mut p, &mut c);
        let pages: Vec<usize> = (0..d.blocks.len()).filter(|&i| d.para(i).unwrap().props.outline_level.is_some() || d.styles.para_format(d.para(i).unwrap().style, &d.para(i).unwrap().props).0.outline_level.is_some()).map(|i| p.page_of(i, 0) + 1).collect();
        let want: Vec<String> = toc_entries(&d, 3).iter().zip(&pages).map(|(e, n)| format!("{} {n}", e.text)).collect();
        assert_eq!(shown(&d), want);
        assert!(pages.windows(2).all(|w| w[0] <= w[1]) && pages.last() > Some(&2), "{pages:?}");
        // Up to date: no ops.
        assert!(toc_ops(&mut d, 0, 3).is_empty());
        // A new heading: the update lists it, keeping the old entries' ids.
        let ids: Vec<BlockId> = (0..8).map(|i| d.para(i).unwrap().id).collect();
        let h1 = d.styles.by_name("Heading 1").unwrap();
        d.push_para("Appendix", h1, vec![]);
        let ops = toc_ops(&mut d, 0, 3);
        run(&mut d, ops);
        assert_eq!(toc_range(&d, None), Some((0, 9)));
        assert_eq!((0..8).map(|i| d.para(i).unwrap().id).collect::<Vec<_>>(), ids);
        settle(&mut d, &mut p, &mut c);
        assert!(shown(&d).last().unwrap().starts_with("Appendix "));
    }

    #[test]
    fn references_follow_their_target() {
        let mut d = book(3, 5);
        let target = d.para(d.blocks.len() - 7).unwrap().id; // "Chapter 3"
        let mut a = d.attrs.get(0).clone();
        a.field = Some(Field::PageRef(target));
        let pa = d.attrs.intern(a.clone());
        a.field = Some(Field::TextRef(target));
        let ta = d.attrs.intern(a);
        let text = format!("See {OBJECT_CHAR} on page {OBJECT_CHAR}.");
        let mut p0 = Para::new(d.new_id(), &text, 0);
        p0.runs = vec![(0, 0), (4, ta), (7, 0), (16, pa), (19, 0)];
        run(&mut d, vec![TextOp::Insert { at: 0, blocks: vec![Block::Para(p0)] }]);
        assert_eq!(d.field_text(Field::TextRef(target)), "Chapter 3", "text shows before pagination");
        assert_eq!(d.field_text(Field::PageRef(target)), "?");
        let (mut c, mut p) = (LayoutCache::default(), Paginator::new(&d));
        settle(&mut d, &mut p, &mut c);
        let ti = d.index_of(target).unwrap();
        assert_eq!(d.field_text(Field::PageRef(target)), (p.page_of(ti, 0) + 1).to_string());
        // Retitled: shows the new text once resolved again.
        let n = d.para(ti).unwrap().text.len() as u32;
        run(&mut d, vec![TextOp::Splice { block: ti as u32, at: 0, del: n, ins: crate::ops::Fragment { text: "Results".into(), runs: vec![(0, 0)] } }]);
        p.edit(&d, &mut c, &FixedFonts, crate::model::Edit { first: ti, last: ti + 1, delta: 0 });
        assert_eq!(d.field_text(Field::TextRef(target)), "Chapter 3");
        settle(&mut d, &mut p, &mut c);
        assert_eq!(d.field_text(Field::TextRef(target)), "Results");
        // Target gone: "?".
        run(&mut d, vec![TextOp::Remove { at: ti as u32, n: 1 }]);
        p.edit(&d, &mut c, &FixedFonts, crate::model::Edit { first: ti, last: ti, delta: -1 });
        settle(&mut d, &mut p, &mut c);
        assert_eq!(d.field_text(Field::PageRef(target)), "?");
    }

    #[test]
    fn rounds_are_bounded() {
        // Whatever fields do to pagination, settling stops within MAX_ROUNDS.
        let mut d = book(30, 4);
        let ops = toc_ops(&mut d, 0, 2);
        run(&mut d, ops);
        let (mut c, mut p) = (LayoutCache::default(), Paginator::new(&d));
        assert!(settle(&mut d, &mut p, &mut c) <= MAX_ROUNDS);
    }

    #[test]
    fn toc_options_control_levels_styles_leaders_and_targets() {
        let mut d = book(2, 1);
        let h3 = d.styles.by_name("Heading 3").unwrap();
        d.push_para("Subdetail", h3, vec![]);
        let classic = TocOptions { max_level: 1, style: TocStyle::Classic, leader: Leader::Dots, show_page_numbers: true };
        let ops = toc_ops_with(&mut d, 0, classic);
        run(&mut d, ops);
        assert_eq!(toc_range(&d, None), Some((0, 2)), "only level 1 headings");
        assert!(toc_ops_with(&mut d, 0, classic).is_empty(), "current at max_level 1");

        // Expand depth to 3 and switch style to Modern with dash leader.
        let modern = TocOptions { max_level: 3, style: TocStyle::Modern, leader: Leader::Dashes, show_page_numbers: true };
        let ops = toc_ops_with(&mut d, 0, modern);
        assert!(!ops.is_empty(), "style/depth change regenerates TOC");
        run(&mut d, ops);
        assert_eq!(toc_range(&d, None), Some((0, 5)), "H1 + H2 + H3 included");
        let p0 = d.para(0).unwrap();
        assert_eq!(d.attrs.get(p0.attr_at(0)).bold, Some(true));
        assert_eq!(d.attrs.get(p0.attr_at(0)).color, Some(0x1F4E79));
        assert_eq!(p0.props.tabs.as_ref().unwrap()[0].leader, Leader::Dashes);
        assert!(toc_ops_with(&mut d, 0, modern).is_empty(), "current after update");

        // Switch style to Formal without page numbers; toc_target still finds the heading.
        let formal_no_pages = TocOptions { max_level: 2, style: TocStyle::Formal, leader: Leader::None, show_page_numbers: false };
        let ops = toc_ops_with(&mut d, 0, formal_no_pages);
        assert!(!ops.is_empty());
        run(&mut d, ops);
        assert_eq!(toc_range(&d, None), Some((0, 4)));
        let p0 = d.para(0).unwrap();
        assert_eq!(p0.text, "Chapter 1");
        assert!(d.fields_in(p0).is_empty());
        assert_eq!(d.attrs.get(p0.attr_at(0)).caps, Some(Caps::Small));
        let target = d.toc_target(p0).expect("resolves heading without page number");
        assert_eq!(d.para(d.index_of(target).unwrap()).unwrap().text, "Chapter 1");
    }

    #[test]
    fn broader_xrefs_and_note_settings_resolve_and_restart() {
        use crate::model::{Bookmark, ListKind, ListRef, NoteNumFormat, NoteOptions, NoteRestart, NoteSeparator, NoteSettings, Section, SectionStart};
        let mut d = TextDoc::new();
        d.blocks.remove(0);
        let h1 = d.styles.by_name("Heading 1").unwrap();
        let b_head = d.push_para("Chapter One", h1, vec![]);
        let b_bm = d.push_para("Bookmarked paragraph.", 0, vec![]);
        let fig = d.attrs.intern(CharAttrs { sequence: Some(CaptionKind::Figure), ..Default::default() });
        let b_cap = d.push_para(&format!("Figure {OBJECT_CHAR}: Plot"), 0, vec![(0, 0), (7, fig), (10, 0)]);
        let b_item1 = d.push_para("First step", 0, vec![]);
        let b_item2 = d.push_para("Second step", 0, vec![]);
        for idx in [b_item1, b_item2] {
            d.blocks.update(idx, |b| b.as_para_mut().unwrap().props.list = Some(Some(ListRef { id: 1, kind: ListKind::Numbered, level: 0 })));
        }
        let b_fn1 = d.push_para("Text with first footnote.", 0, vec![]);
        let ops = d.insert_note_ops(b_fn1, 4, NoteKind::Foot, "First note", 0);
        run(&mut d, ops);
        let b_sec2 = d.push_para("Section two with second footnote.", 0, vec![]);
        d.blocks.update(b_sec2, |b| b.as_para_mut().unwrap().props.section = Some(Section { start: SectionStart::NextPage, ..Section::default() }));
        let ops = d.insert_note_ops(b_sec2, 7, NoteKind::Foot, "Second note", 0);
        run(&mut d, ops);
        let ops = d.insert_note_ops(b_sec2, 15, NoteKind::End, "An endnote", 0);
        run(&mut d, ops);
        let id_bm = d.para(b_bm).unwrap().id;
        let id_cap = d.para(b_cap).unwrap().id;
        let id_item2 = d.para(b_item2).unwrap().id;
        d.bookmarks.insert("key_point".into(), Bookmark { block: id_bm, offset: 0 });

        // xref_targets enumerates all 6 categories.
        assert_eq!(xref_targets(&d, XrefKind::Heading).len(), 1);
        assert_eq!(xref_targets(&d, XrefKind::Bookmark)[0].block, id_bm);
        assert_eq!(xref_targets(&d, XrefKind::Caption)[0].label, "Figure 1: Plot");
        assert_eq!(xref_targets(&d, XrefKind::NumberedItem).len(), 2);
        assert_eq!(xref_targets(&d, XrefKind::Footnote).len(), 2);
        assert_eq!(xref_targets(&d, XrefKind::Endnote).len(), 1);
        let fn2_id = xref_targets(&d, XrefKind::Footnote)[1].note.unwrap();
        let en1_id = xref_targets(&d, XrefKind::Endnote)[0].note.unwrap();

        // Insert NumRef to item 2 and NoteRef to footnote 2 and endnote 1.
        let num_a = d.attrs.intern(CharAttrs { field: Some(Field::NumRef(id_item2)), ..Default::default() });
        let fn_a = d.attrs.intern(CharAttrs { field: Some(Field::NoteRef(fn2_id)), ..Default::default() });
        let en_a = d.attrs.intern(CharAttrs { field: Some(Field::NoteRef(en1_id)), ..Default::default() });
        let cap_a = d.attrs.intern(CharAttrs { field: Some(Field::TextRef(id_cap)), ..Default::default() });
        d.push_para(&format!("{OBJECT_CHAR}/{OBJECT_CHAR}/{OBJECT_CHAR}/{OBJECT_CHAR}"), 0, vec![(0, num_a), (4, fn_a), (8, en_a), (12, cap_a)]);
        let (mut c, mut p) = (LayoutCache::default(), Paginator::new(&d));
        settle(&mut d, &mut p, &mut c);
        assert_eq!(d.field_text(Field::NumRef(id_item2)), "2.");
        assert_eq!(d.field_text(Field::NoteRef(fn2_id)), "2");
        assert_eq!(d.field_text(Field::NoteRef(en1_id)), "i");
        assert_eq!(d.field_text(Field::TextRef(id_cap)), "Figure 1: Plot");

        // Switch footnote settings to Symbol, start=2, restart per section; endnotes to UpperRoman start=3.
        let mut s = d.settings.clone();
        s.notes = NoteOptions {
            footnote: NoteSettings { format: NoteNumFormat::Symbol, start: 2, restart: NoteRestart::Section, separator: NoteSeparator::Double },
            endnote: NoteSettings { format: NoteNumFormat::UpperRoman, start: 3, restart: NoteRestart::Continuous, separator: NoteSeparator::FullWidth },
        };
        run(&mut d, vec![TextOp::SetSettings { settings: s }]);
        settle(&mut d, &mut p, &mut c);
        assert_eq!(d.note_label(0), "†", "start=2 symbol");
        assert_eq!(d.note_label(fn2_id), "†", "restarted at section 2");
        assert_eq!(d.field_text(Field::NoteRef(fn2_id)), "†");
        assert_eq!(d.field_text(Field::NoteRef(en1_id)), "III");

        // Switch footnote restart to Page (with Decimal start=1): page 1 note 0 -> "1", page 2 note 1 -> "1".
        let mut s = d.settings.clone();
        s.notes.footnote = NoteSettings { format: NoteNumFormat::Decimal, start: 1, restart: NoteRestart::Page, separator: NoteSeparator::Standard };
        run(&mut d, vec![TextOp::SetSettings { settings: s }]);
        settle(&mut d, &mut p, &mut c);
        assert!(p.pages().len() >= 2, "section break puts second note on page 2");
        assert_eq!(d.note_label(0), "1");
        assert_eq!(d.note_label(fn2_id), "1", "restarted on page 2");
        assert_eq!(d.field_text(Field::NoteRef(fn2_id)), "1");
        let _ = b_head;
    }

    #[test]
    fn alphabetical_index_groups_entries_resolves_pages_and_targets() {
        let mut d = TextDoc::new();
        d.blocks.remove(0);
        let xe_algo = d.attrs.intern(CharAttrs { index_entry: IndexEntry::new("Algorithms", None), ..Default::default() });
        let xe_sort = d.attrs.intern(CharAttrs { index_entry: IndexEntry::new("Algorithms", Some("sorting")), ..Default::default() });
        let xe_bsd = d.attrs.intern(CharAttrs { index_entry: IndexEntry::new("BSD", None), ..Default::default() });
        let xe_num = d.attrs.intern(CharAttrs { index_entry: IndexEntry::new("4.4BSD", None), ..Default::default() });

        let b0 = d.push_para(&format!("Intro to algorithms{OBJECT_CHAR} and 4.4BSD{OBJECT_CHAR}."), 0, vec![(0, 0), (19, xe_algo), (22, 0), (33, xe_num), (36, 0)]);
        for _ in 0..8 {
            d.push_para(&"filler text for paging ".repeat(30), 0, vec![]);
        }
        let b_mid = d.push_para(&format!("More on sorting{OBJECT_CHAR} and algorithms{OBJECT_CHAR}."), 0, vec![(0, 0), (15, xe_sort), (18, 0), (33, xe_algo), (36, 0)]);
        for _ in 0..8 {
            d.push_para(&"more filler text ".repeat(30), 0, vec![]);
        }
        let b_end = d.push_para(&format!("FreeBSD inherits from BSD{OBJECT_CHAR}."), 0, vec![(0, 0), (25, xe_bsd), (28, 0)]);

        let (id0, id_mid, id_end) = (d.para(b0).unwrap().id, d.para(b_mid).unwrap().id, d.para(b_end).unwrap().id);
        assert_eq!(index_marks(&d).len(), 5);

        let (mut c, mut p) = (LayoutCache::default(), Paginator::new(&d));
        settle(&mut d, &mut p, &mut c);
        let end_at = d.blocks.len();
        let ops = index_ops_with(&mut d, end_at, Some(p.pages()));
        assert!(!ops.is_empty());
        run(&mut d, ops);
        let (first, end) = index_list_range(&d, None).expect("index range");
        settle(&mut d, &mut p, &mut c);

        // Groups: "#" ("4.4BSD"), "A" ("Algorithms", sub "sorting"), "B" ("BSD").
        let lines: Vec<(u8, String)> = (first..end)
            .map(|i| {
                let q = d.para(i).unwrap();
                let mut shown = String::new();
                for (off, ch) in q.text.char_indices() {
                    if ch == OBJECT_CHAR {
                        if let Some(f) = d.attrs.get(q.attr_at(off as u32)).field {
                            shown.push_str(&d.field_text(f));
                        }
                    } else {
                        shown.push(ch);
                    }
                }
                (q.props.index_list.unwrap(), shown)
            })
            .collect();
        assert_eq!(lines[0], (0, "#".into()));
        assert!(lines[1].0 == 1 && lines[1].1.starts_with("4.4BSD\t1"));
        assert_eq!(lines[2], (0, "A".into()));
        assert_eq!(lines[3].0, 1);
        assert!(lines[3].1.starts_with("Algorithms\t1, "), "got {:?}", lines[3].1);
        assert_eq!(lines[4].0, 2);
        assert!(lines[4].1.starts_with("sorting\t"));
        assert_eq!(lines[5], (0, "B".into()));
        assert_eq!(lines[6].0, 1);
        assert!(lines[6].1.starts_with("BSD\t"));

        // Click-to-follow target resolution hits exact XE mark offsets.
        assert_eq!(d.index_target(d.para(first).unwrap()), None, "letter header has no target");
        assert_eq!(d.index_target(d.para(first + 3).unwrap()), Some((id0, 19)));
        assert_eq!(d.index_target(d.para(first + 4).unwrap()), Some((id_mid, 15)));
        assert_eq!(d.index_target(d.para(first + 6).unwrap()), Some((id_end, 25)));

        // Already up-to-date: no ops.
        assert!(index_ops_with(&mut d, first, Some(p.pages())).is_empty());
    }

    #[test]
    fn citations_and_bibliography_format_apa_chicago_ieee_and_reorder() {
        use crate::model::{BibSource, BibStyle, SourceKind};
        let mut d = TextDoc::new();
        d.blocks.remove(0);
        let s_z = BibSource {
            tag: "Zeta2020".into(),
            kind: SourceKind::Book,
            author: "Zeta, Zoe".into(),
            title: "Systems Design".into(),
            year: "2020".into(),
            publisher: "Tech Press".into(),
            journal: "".into(),
            url: "".into(),
        };
        let s_a = BibSource {
            tag: "Alpha2024".into(),
            kind: SourceKind::Article,
            author: "Alpha, Alice; Beta, Bob".into(),
            title: "Fast Consensus".into(),
            year: "2024".into(),
            publisher: "ACM".into(),
            journal: "Journal of Systems".into(),
            url: "https://example.org/fc".into(),
        };
        let id_z = d.sources.add(s_z).unwrap();
        let id_a = d.sources.add(s_a).unwrap();
        let cz = d.attrs.intern(CharAttrs { field: Some(Field::Citation(id_z)), ..Default::default() });
        let ca = d.attrs.intern(CharAttrs { field: Some(Field::Citation(id_a)), ..Default::default() });
        // Cite Zeta FIRST, Alpha SECOND to verify IEEE citation ordering vs APA/Chicago alphabetical ordering.
        d.push_para(&format!("First {OBJECT_CHAR}, second {OBJECT_CHAR}."), 0, vec![(0, 0), (6, cz), (9, 0), (18, ca), (21, 0)]);

        let (mut c, mut p) = (LayoutCache::default(), Paginator::new(&d));
        // APA (default)
        settle(&mut d, &mut p, &mut c);
        assert_eq!(d.field_text(Field::Citation(id_z)), "(Zeta, 2020)");
        assert_eq!(d.field_text(Field::Citation(id_a)), "(Alpha & Beta, 2024)");
        let end_at = d.blocks.len();
        let ops = bib_ops(&mut d, end_at);
        run(&mut d, ops);
        let (bf, be) = bib_range(&d, None).unwrap();
        assert_eq!(be - bf, 2);
        assert_eq!(d.para(bf).unwrap().text, "Alpha, A., & Beta, B. (2024). Fast Consensus. Journal of Systems. ACM. https://example.org/fc");
        assert_eq!(d.para(bf + 1).unwrap().text, "Zeta, Z. (2020). Systems Design. Tech Press.");
        assert_eq!(bib_entry_block(&d, id_a), Some(bf));
        assert_eq!(bib_entry_block(&d, id_z), Some(bf + 1));

        // Chicago
        let mut s = d.settings.clone();
        s.bib_style = BibStyle::Chicago;
        run(&mut d, vec![TextOp::SetSettings { settings: s }]);
        settle(&mut d, &mut p, &mut c);
        assert_eq!(d.field_text(Field::Citation(id_z)), "(Zeta 2020)");
        assert_eq!(d.field_text(Field::Citation(id_a)), "(Alpha and Beta 2024)");
        let ops = bib_ops(&mut d, bf);
        run(&mut d, ops);
        assert_eq!(d.para(bf).unwrap().text, "Alpha, Alice, and Bob Beta. 2024. \"Fast Consensus.\" Journal of Systems. ACM. https://example.org/fc.");
        assert_eq!(d.para(bf + 1).unwrap().text, "Zeta, Zoe. 2020. Systems Design. Tech Press.");

        // IEEE: Zeta cited first -> [1], Alpha cited second -> [2]
        let mut s = d.settings.clone();
        s.bib_style = BibStyle::Ieee;
        run(&mut d, vec![TextOp::SetSettings { settings: s }]);
        settle(&mut d, &mut p, &mut c);
        assert_eq!(d.field_text(Field::Citation(id_z)), "[1]");
        assert_eq!(d.field_text(Field::Citation(id_a)), "[2]");
        let ops = bib_ops(&mut d, bf);
        run(&mut d, ops);
        assert_eq!(d.para(bf).unwrap().text, "[1] Z. Zeta, Systems Design. Tech Press, 2020.");
        assert_eq!(d.para(bf + 1).unwrap().text, "[2] A. Alpha and B. Beta, \"Fast Consensus,\" Journal of Systems, ACM, 2024. Available: https://example.org/fc");
        assert_eq!(bib_entry_block(&d, id_z), Some(bf));
        assert_eq!(bib_entry_block(&d, id_a), Some(bf + 1));
    }
}
