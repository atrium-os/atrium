//! Smart Find & Replace across shape text, Shape Data (`Property`) keys/values,
//! and Layer names (`docs/spec/officina-diagram.md` §6.4).
//!
//! All case-insensitive matching and replacement is strictly UTF-8 boundary safe
//! (never slicing original strings with byte offsets from lowercased copies) and
//! enforces `officina_diagram::model::MAX_TEXT_PER_SHAPE`.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use officina_diagram::model::{
    CharStyle, Diagram, PageId, ParaStyle, ShapeId, ShapeText, TextRun, MAX_TEXT_PER_SHAPE,
};
use pergola::geom::Rect;
use pergola::node::{Node, TextStyle};
use pergola::reactive::Mutable;
use pergola::text_edit::TextEdit;
use pergola::theme::{font, radius, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{Button, TextField};

/// Which aspect of a shape matched the Find query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchKind {
    Text,
    ShapeData,
    Layer,
}

/// One matching shape located by Smart Find.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FindMatch {
    pub page_idx: usize,
    pub page_id: PageId,
    pub shape_id: ShapeId,
    pub kind: MatchKind,
}

/// Interactive button/submit actions emitted by the floating Find & Replace bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindAction {
    Prev,
    Next,
    Replace,
    ReplaceAll,
    ToggleScope,
    Close,
}

/// Mutable UI & match state for Smart Find & Replace (`Cmd+F` / `Ctrl+F`).
#[derive(Clone)]
pub struct FindState {
    pub open: bool,
    pub query: Mutable<TextEdit>,
    pub replacement: Mutable<TextEdit>,
    pub all_pages: bool,
    pub matches: Vec<FindMatch>,
    pub active_idx: usize,
    last_signature: (String, bool, u64, usize),
}

impl FindState {
    pub fn new(dirty: Arc<AtomicBool>) -> Self {
        FindState {
            open: false,
            query: Mutable::with_dirty(TextEdit::new(""), dirty.clone()),
            replacement: Mutable::with_dirty(TextEdit::new(""), dirty),
            all_pages: false,
            matches: Vec::new(),
            active_idx: 0,
            last_signature: (String::new(), false, 0, usize::MAX),
        }
    }

    pub fn open(&mut self) {
        self.open = true;
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    pub fn query_text(&self) -> String {
        self.query.get_cloned().text().to_string()
    }

    pub fn replacement_text(&self) -> String {
        self.replacement.get_cloned().text().to_string()
    }

    /// Recomputes matches if `(query, all_pages, doc_generation, page_idx)` changed.
    pub fn sync_matches(&mut self, diagram: &Diagram, active_page_idx: usize, generation: u64) {
        let q = self.query_text();
        let sig = (q.clone(), self.all_pages, generation, active_page_idx);
        if sig == self.last_signature {
            return;
        }
        self.last_signature = sig;
        let prev_active = self.active_match();
        self.matches = search_diagram(diagram, active_page_idx, &q, self.all_pages);
        if self.matches.is_empty() {
            self.active_idx = 0;
        } else if let Some(prev) = prev_active {
            if let Some(pos) = self
                .matches
                .iter()
                .position(|m| m.page_id == prev.page_id && m.shape_id == prev.shape_id)
            {
                self.active_idx = pos;
            } else {
                self.active_idx = self.active_idx.min(self.matches.len() - 1);
            }
        } else {
            self.active_idx = self.active_idx.min(self.matches.len() - 1);
        }
    }

    /// Forces a fresh match recomputation on the next sync.
    pub fn force_refresh(&mut self, diagram: &Diagram, active_page_idx: usize, generation: u64) {
        self.last_signature.3 = usize::MAX;
        self.sync_matches(diagram, active_page_idx, generation);
    }

    pub fn active_match(&self) -> Option<FindMatch> {
        self.matches.get(self.active_idx).copied()
    }

    /// Advances to the next match (wrapping around) and returns it.
    pub fn step_next(&mut self) -> Option<FindMatch> {
        let Some(next) = step_match_next(self.active_idx, self.matches.len()) else {
            self.active_idx = 0;
            return None;
        };
        self.active_idx = next;
        self.matches.get(self.active_idx).copied()
    }

    /// Steps to the previous match (wrapping around) and returns it.
    pub fn step_prev(&mut self) -> Option<FindMatch> {
        let Some(prev) = step_match_prev(self.active_idx, self.matches.len()) else {
            self.active_idx = 0;
            return None;
        };
        self.active_idx = prev;
        self.matches.get(self.active_idx).copied()
    }

    /// Returns `(matching_ids_on_page, active_id_on_page)` for canvas highlighting.
    pub fn page_highlights(&self, page_id: PageId) -> (Vec<ShapeId>, Option<ShapeId>) {
        if !self.open || self.matches.is_empty() {
            return (Vec::new(), None);
        }
        let ids: Vec<ShapeId> = self
            .matches
            .iter()
            .filter(|m| m.page_id == page_id)
            .map(|m| m.shape_id)
            .collect();
        let active = self
            .active_match()
            .filter(|m| m.page_id == page_id)
            .map(|m| m.shape_id);
        (ids, active)
    }
}

/// Folds `s` to Unicode lowercase while recording each folded character's source
/// UTF-8 byte range `(orig_start, orig_end)` inside `s`.
fn fold_with_spans(s: &str) -> Vec<(char, usize, usize)> {
    let mut out = Vec::with_capacity(s.len());
    for (byte_idx, ch) in s.char_indices() {
        let end = byte_idx + ch.len_utf8();
        for lc in ch.to_lowercase() {
            out.push((lc, byte_idx, end));
        }
    }
    out
}

/// UTF-8-safe case-insensitive substring predicate aligned with [`replace_case_insensitive`].
pub fn contains_case_insensitive(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let needle_folded: Vec<char> = needle.chars().flat_map(char::to_lowercase).collect();
    if needle_folded.is_empty() {
        return false;
    }
    let hay = fold_with_spans(haystack);
    let nlen = needle_folded.len();
    if hay.len() < nlen {
        return false;
    }
    let mut i = 0;
    while i + nlen <= hay.len() {
        let starts_at_char = i == 0 || hay[i - 1].1 != hay[i].1;
        let ends_at_char = i + nlen == hay.len() || hay[i + nlen - 1].2 != hay[i + nlen].2;
        if starts_at_char
            && ends_at_char
            && (0..nlen).all(|k| hay[i + k].0 == needle_folded[k])
        {
            return true;
        }
        i += 1;
    }
    false
}

/// UTF-8-safe case-insensitive substring replacement bounded by `max_bytes`.
///
/// Returns:
/// - `Ok(Some(replaced))` when at least one occurrence was replaced within `max_bytes`,
/// - `Ok(None)` when `needle` was empty or did not occur in `haystack`,
/// - `Err(())` when the resulting string would exceed `max_bytes`.
pub fn replace_case_insensitive(
    haystack: &str,
    needle: &str,
    replacement: &str,
    max_bytes: usize,
) -> Result<Option<String>, ()> {
    if needle.is_empty() {
        return Ok(None);
    }
    let needle_folded: Vec<char> = needle.chars().flat_map(char::to_lowercase).collect();
    if needle_folded.is_empty() {
        return Ok(None);
    }
    let hay = fold_with_spans(haystack);
    let nlen = needle_folded.len();
    if hay.len() < nlen {
        return Ok(None);
    }

    let mut out = String::new();
    let mut last_orig_byte = 0usize;
    let mut matched = false;
    let mut i = 0usize;

    while i + nlen <= hay.len() {
        let starts_at_char = i == 0 || hay[i - 1].1 != hay[i].1;
        let ends_at_char = i + nlen == hay.len() || hay[i + nlen - 1].2 != hay[i + nlen].2;
        if starts_at_char
            && ends_at_char
            && (0..nlen).all(|k| hay[i + k].0 == needle_folded[k])
        {
            let match_start = hay[i].1;
            let match_end = hay[i + nlen - 1].2;
            let prefix = &haystack[last_orig_byte..match_start];
            let next_len = out
                .len()
                .saturating_add(prefix.len())
                .saturating_add(replacement.len());
            if next_len > max_bytes {
                return Err(());
            }
            out.push_str(prefix);
            out.push_str(replacement);
            last_orig_byte = match_end;
            matched = true;
            i += nlen;
        } else {
            i += 1;
        }
    }

    if !matched {
        return Ok(None);
    }

    let tail = &haystack[last_orig_byte..];
    if out.len().saturating_add(tail.len()) > max_bytes {
        return Err(());
    }
    out.push_str(tail);
    Ok(Some(out))
}

/// Searches the active page (or all pages when `all_pages` is true) for shapes
/// matching `query` across shape text, Shape Data (`Property`) key/label/value,
/// or assigned Layer names (case-insensitive substring).
pub fn search_diagram(
    diagram: &Diagram,
    active_page_idx: usize,
    query: &str,
    all_pages: bool,
) -> Vec<FindMatch> {
    if query.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let page_indices: Vec<usize> = if all_pages {
        (0..diagram.pages.len()).collect()
    } else if active_page_idx < diagram.pages.len() {
        vec![active_page_idx]
    } else {
        Vec::new()
    };

    for page_idx in page_indices {
        let Some(page) = diagram.pages.get(page_idx) else {
            continue;
        };
        for sh in &page.shapes {
            let plain = sh.text.plain_string();
            if contains_case_insensitive(&plain, query) {
                out.push(FindMatch {
                    page_idx,
                    page_id: page.id,
                    shape_id: sh.id,
                    kind: MatchKind::Text,
                });
                continue;
            }
            let prop_hit = sh.properties.iter().any(|p| {
                contains_case_insensitive(&p.name, query)
                    || contains_case_insensitive(&p.label, query)
                    || contains_case_insensitive(&p.value, query)
            });
            if prop_hit {
                out.push(FindMatch {
                    page_idx,
                    page_id: page.id,
                    shape_id: sh.id,
                    kind: MatchKind::ShapeData,
                });
                continue;
            }
            let layer_hit = sh.layer_members.iter().any(|&lid| {
                page.layers
                    .iter()
                    .find(|l| l.id == lid)
                    .is_some_and(|l| contains_case_insensitive(&l.name, query))
            });
            if layer_hit {
                out.push(FindMatch {
                    page_idx,
                    page_id: page.id,
                    shape_id: sh.id,
                    kind: MatchKind::Layer,
                });
            }
        }
    }
    out
}

/// Replaces all case-insensitive occurrences of `needle` with `replacement` inside
/// a [`ShapeText`], preserving character/paragraph styles, tabs, fields, and text
/// transform while enforcing [`MAX_TEXT_PER_SHAPE`].
pub fn replace_in_shape_text(
    text: &ShapeText,
    needle: &str,
    replacement: &str,
) -> Result<Option<ShapeText>, ()> {
    if needle.is_empty() {
        return Ok(None);
    }

    let mut next = text.clone();
    let mut changed = false;
    let mut total_bytes = 0usize;

    for run in &mut next.runs {
        if let Some(fix) = run.field_ix {
            let field_bytes = text
                .fields
                .iter()
                .find(|f| f.ix == fix)
                .map_or(run.text.len(), |f| f.cached.len().max(run.text.len()));
            total_bytes = total_bytes.saturating_add(field_bytes);
            if total_bytes > MAX_TEXT_PER_SHAPE {
                return Err(());
            }
            continue;
        }
        let budget = MAX_TEXT_PER_SHAPE.saturating_sub(total_bytes);
        match replace_case_insensitive(&run.text, needle, replacement, budget)? {
            Some(updated) => {
                total_bytes = total_bytes.saturating_add(updated.len());
                run.text = updated;
                changed = true;
            }
            None => {
                total_bytes = total_bytes.saturating_add(run.text.len());
                if total_bytes > MAX_TEXT_PER_SHAPE {
                    return Err(());
                }
            }
        }
    }

    if changed {
        return Ok(Some(next));
    }

    // Fallback: if a match spanned across multiple non-field runs, coalesce safely.
    if text.fields.is_empty()
        && text.runs.len() > 1
        && text.runs.iter().all(|r| r.field_ix.is_none())
    {
        let plain = text.plain_string();
        if let Some(updated) = replace_case_insensitive(&plain, needle, replacement, MAX_TEXT_PER_SHAPE)? {
            let cs = text.char_styles.first().cloned().unwrap_or_else(CharStyle::default);
            let ps = text.para_styles.first().cloned().unwrap_or_else(ParaStyle::default);
            let runs = if updated.is_empty() {
                Vec::new()
            } else {
                vec![TextRun {
                    text: updated,
                    char_ix: cs.ix,
                    para_ix: ps.ix,
                    field_ix: None,
                }]
            };
            return Ok(Some(ShapeText {
                runs,
                char_styles: vec![cs],
                para_styles: vec![ps],
                tabs: text.tabs.clone(),
                fields: Vec::new(),
                xform: text.xform,
            }));
        }
    }

    Ok(None)
}

/// Renders the floating Smart Find & Replace bar at the top-right of the canvas viewport.
pub fn render_find_bar(
    ctx: &mut Ctx,
    viewport: Rect,
    state: &FindState,
    on_action: impl Fn(FindAction) + Clone + Send + Sync + 'static,
) {
    if !state.open {
        return;
    }
    let t = ctx.theme;
    let bar_w = 436.0_f32.min((viewport.w() - 16.0).max(260.0));
    let bar_h = 84.0;
    let bx = (viewport.x() + viewport.w() - bar_w - 10.0).max(viewport.x() + 6.0);
    let by = viewport.y() + 8.0;
    let bar = Rect::new(bx, by, bar_w, bar_h);

    // Panel border + elevated background (absorbs clicks so canvas doesn't steal them).
    ctx.add(Node::Rect {
        rect: bar,
        fill: t.border_strong(),
        radius: radius::MD,
    });
    ctx.add(Node::Rect {
        rect: Rect::new(bar.x() + 1.0, bar.y() + 1.0, bar.w() - 2.0, bar.h() - 2.0),
        fill: t.bg_elevated(),
        radius: radius::MD,
    });

    let pad = 8.0;
    let row1_y = bar.y() + 6.0;
    let row2_y = bar.y() + 44.0;
    let field_w = (bar.w() - 226.0).max(96.0);

    // Row 1: Find input + Match counter + Prev / Next / Close buttons.
    let act_submit = on_action.clone();
    TextField::new(state.query.clone())
        .key(0xF1D0_0001)
        .placeholder("Find text, Shape Data, Layer…")
        .autofocus(true)
        .at(bar.x() + pad, row1_y)
        .width(field_w)
        .on_submit(move |_| act_submit(FindAction::Next))
        .render(ctx);

    let mut rx = bar.x() + pad + field_w + 6.0;
    let count_lbl = if state.matches.is_empty() {
        "0/0".to_string()
    } else {
        format!("{}/{}", state.active_idx + 1, state.matches.len())
    };
    ctx.add(Node::Text {
        rect: Rect::new(rx, row1_y + 7.0, 44.0, 16.0),
        content: count_lbl,
        style: TextStyle {
            family: font::MONO.into(),
            size: type_size::XS,
            weight: Weight::Medium,
            color: t.text_secondary(),
        },
    });
    rx += 46.0;

    let act_prev = on_action.clone();
    Button::secondary("Prev")
        .tooltip("Previous match")
        .at(rx, row1_y)
        .width(48.0)
        .on_click(move || act_prev(FindAction::Prev))
        .render(ctx);
    rx += 52.0;

    let act_next = on_action.clone();
    Button::secondary("Next")
        .tooltip("Next match")
        .at(rx, row1_y)
        .width(48.0)
        .on_click(move || act_next(FindAction::Next))
        .render(ctx);
    rx += 52.0;

    let act_close = on_action.clone();
    Button::ghost("×")
        .tooltip("Close Find & Replace (Esc)")
        .at(rx, row1_y)
        .width(26.0)
        .on_click(move || act_close(FindAction::Close))
        .render(ctx);

    // Row 2: Replace input + Scope toggle + Replace / Replace All buttons.
    let act_rep_submit = on_action.clone();
    TextField::new(state.replacement.clone())
        .key(0xF1D0_0002)
        .placeholder("Replace shape text…")
        .at(bar.x() + pad, row2_y)
        .width(field_w)
        .on_submit(move |_| act_rep_submit(FindAction::Replace))
        .render(ctx);

    let mut bx2 = bar.x() + pad + field_w + 6.0;
    let act_scope = on_action.clone();
    let scope_btn = if state.all_pages {
        Button::primary("All Pg")
    } else {
        Button::secondary("Page")
    };
    scope_btn
        .tooltip("Toggle search scope between active page and all pages")
        .at(bx2, row2_y)
        .width(56.0)
        .on_click(move || act_scope(FindAction::ToggleScope))
        .render(ctx);
    bx2 += 60.0;

    let act_rep = on_action.clone();
    Button::secondary("Repl")
        .tooltip("Replace active match")
        .at(bx2, row2_y)
        .width(52.0)
        .on_click(move || act_rep(FindAction::Replace))
        .render(ctx);
    bx2 += 56.0;

    let act_rep_all = on_action;
    Button::primary("Repl All")
        .tooltip("Replace all matching shape text in one atomic undoable step")
        .at(bx2, row2_y)
        .width(64.0)
        .on_click(move || act_rep_all(FindAction::ReplaceAll))
        .render(ctx);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_safe_case_insensitive_replace_handles_multibyte_and_turkish_i() {
        // Turkish capital I with dot above ('İ', 2 UTF-8 bytes) lowercases to 'i' + '\u{0307}' (3 bytes).
        let s = "Alpha İstanbul Beta élan";
        assert!(contains_case_insensitive(s, "élan"));
        assert!(contains_case_insensitive(s, "ALPHA"));
        let replaced = replace_case_insensitive(s, "beta", "Γάμμα", MAX_TEXT_PER_SHAPE)
            .expect("within limit")
            .expect("should match");
        assert_eq!(replaced, "Alpha İstanbul Γάμμα élan");

        let replaced_accent = replace_case_insensitive(s, "ÉLAN", "ok", MAX_TEXT_PER_SHAPE)
            .expect("within limit")
            .expect("should match");
        assert_eq!(replaced_accent, "Alpha İstanbul Beta ok");
    }

    #[test]
    fn replace_enforces_max_text_per_shape_bound() {
        let res = replace_case_insensitive("aaaa", "a", "0123456789", 16);
        assert!(res.is_err(), "replacement exceeding max_bytes must fail cleanly");
    }

    #[test]
    fn replace_in_shape_text_rejects_trailing_field_run_exceeding_cap() {
        use officina_diagram::model::TextField;

        let base_len = MAX_TEXT_PER_SHAPE - 4;
        let st = ShapeText {
            runs: vec![
                TextRun {
                    text: format!("{}a", "x".repeat(base_len - 1)),
                    char_ix: 0,
                    para_ix: 0,
                    field_ix: None,
                },
                TextRun {
                    text: "field_text".into(),
                    char_ix: 0,
                    para_ix: 0,
                    field_ix: Some(0),
                },
            ],
            char_styles: vec![CharStyle::default()],
            para_styles: vec![ParaStyle::default()],
            tabs: Vec::new(),
            fields: vec![TextField {
                ix: 0,
                formula: "PageName".into(),
                format: String::new(),
                cached: "field_text".into(),
            }],
            xform: None,
        };
        // Run 0 expands by +2 bytes (still <= MAX_TEXT_PER_SHAPE on its own),
        // then trailing field run pushes total past MAX_TEXT_PER_SHAPE.
        let res = replace_in_shape_text(&st, "a", "bbb");
        assert!(
            res.is_err(),
            "trailing field run pushing total bytes over MAX_TEXT_PER_SHAPE must be rejected"
        );
    }
}

/// Advances match cursor cyclically without overflowing at `usize::MAX`.
#[inline]
pub(crate) const fn step_match_next(active: usize, len: usize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let cur = active % len;
    Some(if cur == len - 1 { 0 } else { cur + 1 })
}

/// Moves match cursor backward cyclically across `0..len`.
#[inline]
pub(crate) const fn step_match_prev(active: usize, len: usize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let cur = active % len;
    Some(if cur == 0 { len - 1 } else { cur - 1 })
}

/// Checked total byte count for shape text runs within [`MAX_TEXT_PER_SHAPE`].
#[inline]
#[cfg_attr(not(any(test, kani)), allow(dead_code))]
pub(crate) fn checked_shape_text_budget(used: usize, add: usize) -> Option<usize> {
    used.checked_add(add).filter(|&total| total <= MAX_TEXT_PER_SHAPE)
}

#[cfg(test)]
mod w21_tests {
    use super::*;

    #[test]
    fn match_stepping_overflow_and_text_budget() {
        assert_eq!(step_match_next(usize::MAX, 0), None);
        assert_eq!(step_match_next(usize::MAX, 3), Some((usize::MAX % 3 + 1) % 3));
        assert_eq!(step_match_next(2, 3), Some(0));
        assert_eq!(step_match_prev(0, 3), Some(2));
        assert_eq!(step_match_prev(5, 3), Some(1));
        assert_eq!(step_match_prev(0, 0), None);
        assert_eq!(checked_shape_text_budget(MAX_TEXT_PER_SHAPE, 0), Some(MAX_TEXT_PER_SHAPE));
        assert_eq!(checked_shape_text_budget(MAX_TEXT_PER_SHAPE, 1), None);
        assert_eq!(checked_shape_text_budget(usize::MAX, 1), None);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_step_match_next() {
        let active: usize = kani::any();
        let len: usize = kani::any();
        match step_match_next(active, len) {
            None => { assert_eq!(len, 0); }
            Some(idx) => {
                assert!(len > 0);
                assert!(idx < len);
            }
        }
    }

    #[kani::proof]
    fn verify_step_match_prev() {
        let active: usize = kani::any();
        let len: usize = kani::any();
        match step_match_prev(active, len) {
            None => { assert_eq!(len, 0); }
            Some(idx) => {
                assert!(len > 0);
                assert!(idx < len);
            }
        }
    }

    #[kani::proof]
    fn verify_checked_shape_text_budget() {
        let used: usize = kani::any();
        let add: usize = kani::any();
        match checked_shape_text_budget(used, add) {
            None => {}
            Some(total) => {
                assert!(total >= used && total >= add);
                assert!(total <= MAX_TEXT_PER_SHAPE);
            }
        }
    }
}
