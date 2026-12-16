//! `CommandPalette<Cmd>` — fuzzy-searchable modal Command Palette
//! (`docs/design/atrium-visual-language.md`, `docs/spec/officina-ui.md` §5.1, §5.2).
//!
//! Universal `Ctrl+Shift+P` / `Cmd+Shift+P` command overlay for all Atrium
//! desktop applications:
//! - Generic over any `Cmd: Clone + 'static`.
//! - Optional category tag pills (`11 pt` `type_size::XS`), right-aligned
//!   shortcut hints (`13 pt` `font::MONO`), and calm `accent_bg()`/`accent_fg()`
//!   + `2 px accent_mark` selection highlight (never solid `accent_fill`).
//! - Keyboard `Up`/`Down`/`Enter`/`Esc`, scrolling visible window, stable row
//!   `NodeId`s, and bounded query scoring (zero panics on empty, non-ASCII, or
//!   arbitrarily long inputs).

use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use pergola::event::{Event, Key, KeyEventKind};
use pergola::geom::Rect;
use pergola::node::{Node, TextStyle};
use pergola::reactive::Mutable;
use pergola::text_edit::TextEdit;
use pergola::theme::{font, radius, space, stroke, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{phosphor, TextField};

/// Maximum query characters evaluated during fuzzy matching so pasted megabyte
/// strings never stall the UI thread.
pub const MAX_QUERY_CHARS: usize = 128;
/// Default maximum number of visible rows in the palette list.
pub const DEFAULT_MAX_VISIBLE: usize = 8;

/// Returns `true` when `ev` is the universal Atrium Command Palette trigger
/// (`Ctrl+Shift+P` or `Cmd+Shift+P`). Apps should check this *before* `Ctrl+P`
/// (`Print`, which must require `!modifiers.shift`).
pub fn palette_trigger_hit(ev: &Event) -> bool {
    CommandPaletteState::is_trigger_shortcut(ev)
}

/// One command entry surfaced in [`CommandPalette`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteEntry<Cmd> {
    pub label: String,
    pub category: Option<String>,
    pub shortcut: String,
    pub cmd: Cmd,
}

impl<Cmd> PaletteEntry<Cmd> {
    pub fn new(label: impl Into<String>, cmd: Cmd) -> Self {
        Self {
            label: label.into(),
            category: None,
            shortcut: String::new(),
            cmd,
        }
    }

    pub fn category(mut self, cat: impl Into<String>) -> Self {
        let s = cat.into();
        if !s.is_empty() {
            self.category = Some(s);
        }
        self
    }

    pub fn shortcut(mut self, sc: impl Into<String>) -> Self {
        self.shortcut = sc.into();
        self
    }
}

/// Persistent reactive state for [`CommandPalette`].
#[derive(Clone)]
pub struct CommandPaletteState {
    pub open: Mutable<bool>,
    pub query: Mutable<TextEdit>,
    pub selected: Mutable<usize>,
}

impl CommandPaletteState {
    pub fn new() -> Self {
        Self {
            open: Mutable::new(false),
            query: Mutable::new(TextEdit::new("")),
            selected: Mutable::new(0),
        }
    }

    pub fn with_dirty(dirty: Arc<AtomicBool>) -> Self {
        Self {
            open: Mutable::with_dirty(false, dirty.clone()),
            query: Mutable::with_dirty(TextEdit::new(""), dirty.clone()),
            selected: Mutable::with_dirty(0, dirty),
        }
    }

    pub fn is_open(&self) -> bool {
        self.open.get()
    }

    pub fn open(&self) {
        self.selected.set(0);
        self.query.set(TextEdit::new(""));
        self.open.set(true);
    }

    pub fn close(&self) {
        self.open.set(false);
    }

    pub fn toggle(&self) {
        if self.is_open() {
            self.close();
        } else {
            self.open();
        }
    }

    /// Returns `true` when `ev` is the universal Command Palette trigger
    /// (`Ctrl+Shift+P` or `Cmd+Shift+P`). Apps should check this *before*
    /// `Ctrl+P` (`Print`, which must require `!modifiers.shift`).
    pub fn is_trigger_shortcut(ev: &Event) -> bool {
        let Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Char,
            modifiers,
            chars,
        } = ev
        else {
            return false;
        };
        (modifiers.ctrl || modifiers.meta)
            && modifiers.shift
            && !modifiers.alt
            && chars.eq_ignore_ascii_case("p")
    }

    /// Returns all matching entries sorted deterministically by fuzzy relevance
    /// (prefix → substring → ordered subsequence, ties broken by original order).
    pub fn matches<'a, Cmd>(&self, entries: &'a [PaletteEntry<Cmd>]) -> Vec<&'a PaletteEntry<Cmd>> {
        let raw = self.query.get_cloned();
        let trimmed = raw.text().trim();
        if trimmed.is_empty() {
            return entries.iter().collect();
        }
        let needle: String = trimmed
            .chars()
            .take(MAX_QUERY_CHARS)
            .flat_map(char::to_lowercase)
            .collect();
        if needle.is_empty() {
            return entries.iter().collect();
        }

        let mut scored: Vec<(usize, usize, &'a PaletteEntry<Cmd>)> = entries
            .iter()
            .enumerate()
            .filter_map(|(idx, e)| {
                let label_lc = e.label.to_lowercase();
                let mut best = fuzzy_score(&label_lc, &needle);
                if let Some(cat) = &e.category {
                    let combined = format!("{} {}", cat.to_lowercase(), label_lc);
                    if let Some(cs) = fuzzy_score(&combined, &needle) {
                        let weighted = cs + 5;
                        best = Some(best.map_or(weighted, |b| b.min(weighted)));
                    }
                }
                best.map(|s| (s, idx, e))
            })
            .collect();
        scored.sort_by_key(|(score, idx, _)| (*score, *idx));
        scored.into_iter().map(|(_, _, e)| e).collect()
    }

    /// Handles `Escape`, `Up`, `Down`, and `Enter` while the palette is open.
    /// Returns:
    /// - `None` if the event was not handled (or palette is closed),
    /// - `Some(None)` if handled (navigation or dismiss),
    /// - `Some(Some(cmd))` if a command was confirmed via `Enter`.
    pub fn handle_key<Cmd: Clone>(
        &self,
        ev: &Event,
        entries: &[PaletteEntry<Cmd>],
    ) -> Option<Option<Cmd>> {
        if !self.is_open() {
            return None;
        }
        let Event::Key { kind, key, .. } = ev else {
            return None;
        };
        if !kind.pressed() {
            return None;
        }
        let items = self.matches(entries);
        match key {
            Key::Escape => {
                self.close();
                Some(None)
            }
            Key::Down => {
                if !items.is_empty() {
                    let cur = self.selected.get();
                    self.selected.set(step_selection(cur, items.len(), true));
                }
                Some(None)
            }
            Key::Up => {
                if !items.is_empty() {
                    let cur = self.selected.get();
                    self.selected.set(step_selection(cur, items.len(), false));
                }
                Some(None)
            }
            Key::Enter => {
                if *kind == KeyEventKind::Down {
                    let sel = self.selected.get();
                    let chosen = items
                        .get(sel)
                        .or_else(|| items.first())
                        .map(|e| e.cmd.clone());
                    self.close();
                    Some(chosen)
                } else {
                    // Swallow key-repeat Enter so it never leaks to TextField::on_submit.
                    Some(None)
                }
            }
            _ => None,
        }
    }
}

impl Default for CommandPaletteState {
    fn default() -> Self {
        Self::new()
    }
}

/// Deterministic fuzzy matcher: prefers prefix matches, then substring matches,
/// then the tightest ordered subsequence match (minimizing internal gaps).
pub fn fuzzy_score(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if haystack.starts_with(needle) {
        return Some(0);
    }
    if let Some(pos) = haystack.find(needle) {
        return Some(10 + pos);
    }
    let h_chars: Vec<char> = haystack.chars().collect();
    let n_chars: Vec<char> = needle.chars().collect();
    let first = *n_chars.first()?;
    let mut best: Option<usize> = None;
    let mut attempts = 0usize;

    for (start_idx, &ch) in h_chars.iter().enumerate() {
        if ch != first {
            continue;
        }
        attempts += 1;
        if attempts > 32 {
            break;
        }
        let mut hi = start_idx + 1;
        let mut internal_gaps = 0usize;
        let mut matched_all = true;
        for &nc in &n_chars[1..] {
            let mut found = false;
            while hi < h_chars.len() {
                if h_chars[hi] == nc {
                    hi += 1;
                    found = true;
                    break;
                }
                internal_gaps = internal_gaps.saturating_add(1);
                hi += 1;
            }
            if !found {
                matched_all = false;
                break;
            }
        }
        if matched_all {
            let score = 100usize
                .saturating_add(internal_gaps.saturating_mul(4))
                .saturating_add(start_idx);
            best = Some(best.map_or(score, |b| b.min(score)));
        }
    }
    best
}

/// Reusable centered modal Command Palette widget.
///
/// While [`CommandPaletteState::is_open`] is `true`, callers should dispatch
/// keyboard events through [`CommandPaletteState::handle_key`] before
/// `App::handle_event` so `Up`/`Down`/`Enter`/`Escape` navigate the list even
/// while the search `TextField` holds keyboard focus.
pub struct CommandPalette<'a, Cmd: Clone + 'static> {
    pub state: CommandPaletteState,
    pub entries: &'a [PaletteEntry<Cmd>],
    pub viewport_w: f32,
    pub viewport_h: f32,
    pub max_visible: usize,
    pub placeholder: String,
    on_pick: Rc<dyn Fn(Cmd)>,
    on_close: Option<Rc<dyn Fn()>>,
}

impl<'a, Cmd: Clone + 'static> CommandPalette<'a, Cmd> {
    pub fn new(
        state: CommandPaletteState,
        entries: &'a [PaletteEntry<Cmd>],
        viewport_w: f32,
        viewport_h: f32,
        on_pick: impl Fn(Cmd) + 'static,
    ) -> Self {
        Self {
            state,
            entries,
            viewport_w: viewport_w.max(320.0),
            viewport_h: viewport_h.max(240.0),
            max_visible: DEFAULT_MAX_VISIBLE,
            placeholder: "Type a command… (Enter to run, Esc to close)".into(),
            on_pick: Rc::new(on_pick),
            on_close: None,
        }
    }

    pub fn max_visible(mut self, n: usize) -> Self {
        self.max_visible = n.clamp(1, 20);
        self
    }

    pub fn placeholder(mut self, text: impl Into<String>) -> Self {
        self.placeholder = text.into();
        self
    }

    pub fn on_close(mut self, f: impl Fn() + 'static) -> Self {
        self.on_close = Some(Rc::new(f));
        self
    }
}

impl<'a, Cmd: Clone + 'static> View for CommandPalette<'a, Cmd> {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        if !self.state.is_open() {
            return;
        }

        let t = ctx.theme;
        let win_w = self.viewport_w;
        let win_h = self.viewport_h;
        let max_vis = self.max_visible;

        let all_matches = self.state.matches(self.entries);
        let total_matches = all_matches.len();
        let sel = if total_matches == 0 {
            0
        } else {
            self.state.selected.get().min(total_matches - 1)
        };
        let win_start = if total_matches <= max_vis {
            0
        } else if sel >= max_vis {
            (sel + 1 - max_vis).min(total_matches - max_vis)
        } else {
            0
        };
        let win_end = (win_start + max_vis).min(total_matches);
        let visible_entries: Vec<PaletteEntry<Cmd>> = all_matches[win_start..win_end]
            .iter()
            .map(|e| (*e).clone())
            .collect();
        let sel_in_window = sel.saturating_sub(win_start);
        let selected_cmd = all_matches
            .get(sel)
            .or_else(|| all_matches.first())
            .map(|e| (*e).cmd.clone());

        let row_h = 30.0;
        let w = 480.0_f32.min((win_w - 40.0).max(280.0));
        let rows_h = if visible_entries.is_empty() {
            32.0
        } else {
            visible_entries.len() as f32 * row_h
        };
        let h = 58.0 + rows_h + space::XS;
        let x = ((win_w - w) * 0.5).max(16.0);
        let y = (win_h * 0.12).max(48.0).min((win_h - h - 16.0).max(16.0));
        let panel = Rect::new(x, y, w, h);

        let state = self.state.clone();
        let placeholder = self.placeholder.clone();
        let on_pick = self.on_pick.clone();
        let on_close = self.on_close.clone();

        ctx.overlay(move |ctx| {
            // Semantic scrim backdrop (click dismisses).
            let scrim = ctx.add(Node::Rect {
                rect: Rect::new(0.0, 0.0, win_w, win_h),
                fill: t.scrim(),
                radius: 0.0,
            });
            let st_scrim = state.clone();
            let close_scrim = on_close.clone();
            ctx.on_click(scrim, move || {
                st_scrim.close();
                if let Some(f) = &close_scrim {
                    f();
                }
            });

            // Elevated modal card (1 px border_default + bg_elevated fill).
            let card = ctx.push(Node::Rect {
                rect: panel,
                fill: t.border_default(),
                radius: radius::MD,
            });
            // Absorb clicks on card surface so they don't bubble to scrim.
            ctx.on_click(card, || {});
            ctx.add(Node::Rect {
                rect: Rect::new(
                    panel.x() + stroke::DEFAULT,
                    panel.y() + stroke::DEFAULT,
                    (panel.w() - 2.0 * stroke::DEFAULT).max(1.0),
                    (panel.h() - 2.0 * stroke::DEFAULT).max(1.0),
                ),
                fill: t.bg_elevated(),
                radius: (radius::MD - stroke::DEFAULT).max(0.0),
            });

            // Keyboard navigation (Up/Down/Esc) on card wrapper so key events
            // bubbling up from TextField work out of the box too.
            let st_nav = state.clone();
            let close_nav = on_close.clone();
            let nav_count = total_matches;
            ctx.on_key(card, move |ev| {
                let Event::Key { kind, key, .. } = ev else {
                    return;
                };
                if !kind.pressed() {
                    return;
                }
                match key {
                    Key::Escape => {
                        st_nav.close();
                        if let Some(f) = &close_nav {
                            f();
                        }
                    }
                    Key::Down if nav_count > 0 => {
                        let cur = st_nav.selected.get();
                        st_nav.selected.set(if cur + 1 >= nav_count { 0 } else { cur + 1 });
                    }
                    Key::Up if nav_count > 0 => {
                        let cur = st_nav.selected.get().min(nav_count - 1);
                        st_nav.selected.set(if cur == 0 { nav_count - 1 } else { cur - 1 });
                    }
                    _ => {}
                }
            });

            let pad = space::SM;
            let iw = (panel.w() - 2.0 * pad).max(40.0);

            // Search icon + TextField
            let search_ic_st = TextStyle {
                family: font::ICONS.into(),
                size: 16.0,
                weight: Weight::Regular,
                color: t.text_tertiary(),
            };
            let ic_m = Node::measure_text(&phosphor::MAGNIFYING_GLASS.to_string(), &search_ic_st);
            ctx.add(Node::Text {
                rect: Rect::new(
                    panel.x() + pad,
                    panel.y() + pad + (32.0 - ic_m.h) / 2.0,
                    ic_m.w,
                    ic_m.h,
                ),
                content: phosphor::MAGNIFYING_GLASS.to_string(),
                style: search_ic_st,
            });

            let tf_x = panel.x() + pad + ic_m.w + space::XS;
            let tf_w = (iw - ic_m.w - space::XS).max(40.0);
            let pick_submit = on_pick.clone();
            let st_submit = state.clone();
            let st_esc = state.clone();
            let close_esc = on_close.clone();

            TextField::new(state.query.clone())
                .placeholder(placeholder.clone())
                .autofocus(true)
                .at(tf_x, panel.y() + pad)
                .width(tf_w)
                .on_submit(move |_| {
                    if let Some(cmd) = selected_cmd.clone() {
                        st_submit.close();
                        pick_submit(cmd);
                    }
                })
                .on_escape(move || {
                    st_esc.close();
                    if let Some(f) = &close_esc {
                        f();
                    }
                })
                .render(ctx);

            // Hairline separator below input
            let sep_y = panel.y() + 50.0;
            ctx.add(Node::Rect {
                rect: Rect::new(
                    panel.x() + stroke::DEFAULT,
                    sep_y,
                    (panel.w() - 2.0 * stroke::DEFAULT).max(1.0),
                    stroke::DEFAULT,
                ),
                fill: t.border_default(),
                radius: 0.0,
            });

            let mut ry = sep_y + 6.0;
            if visible_entries.is_empty() {
                let st = TextStyle {
                    family: font::SANS.into(),
                    size: type_size::SM,
                    weight: Weight::Regular,
                    color: t.text_secondary(),
                };
                let m = Node::measure_text("No matching commands", &st);
                ctx.add(Node::Text {
                    rect: Rect::new(panel.x() + pad, ry + (28.0 - m.h) / 2.0, m.w, m.h),
                    content: "No matching commands".into(),
                    style: st,
                });
            } else {
                for (i, entry) in visible_entries.iter().enumerate() {
                    let row_r = Rect::new(
                        panel.x() + space::XS,
                        ry,
                        (panel.w() - 2.0 * space::XS).max(1.0),
                        row_h,
                    );
                    let is_sel = i == sel_in_window;

                    let row_hit = ctx.add(Node::Rect {
                        rect: row_r,
                        fill: pergola::Color::TRANSPARENT,
                        radius: radius::XS,
                    });
                    let hov = ctx.is_hovered(row_hit);
                    let row_bg = if is_sel {
                        t.accent_bg()
                    } else if hov {
                        t.state_hover()
                    } else {
                        pergola::Color::TRANSPARENT
                    };
                    if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(row_hit) {
                        *fill = row_bg;
                    }
                    // Always emit the selection accent bar (transparent when inactive)
                    // so row NodeIds remain stable as selection moves.
                    ctx.tree.insert(
                        Some(row_hit),
                        Node::Rect {
                            rect: Rect::new(
                                row_r.x() + 2.0,
                                row_r.y() + 5.0,
                                2.0,
                                row_r.h() - 10.0,
                            ),
                            fill: if is_sel {
                                t.accent_mark()
                            } else {
                                pergola::Color::TRANSPARENT
                            },
                            radius: 1.0,
                        },
                    );

                    let mut lx = row_r.x() + space::XS + 4.0;
                    let mut rx = row_r.x() + row_r.w() - space::XS;

                    // Optional category tag pill (11 pt XS)
                    if let Some(cat) = &entry.category {
                        let cat_st = TextStyle {
                            family: font::SANS.into(),
                            size: type_size::XS,
                            weight: Weight::Medium,
                            color: if is_sel {
                                t.accent_fg()
                            } else {
                                t.text_secondary()
                            },
                        };
                        let cm = Node::measure_text(cat, &cat_st);
                        let pill_w = cm.w + 10.0;
                        let pill_h = 18.0;
                        let pill_y = row_r.y() + (row_r.h() - pill_h) / 2.0;
                        ctx.tree.insert(
                            Some(row_hit),
                            Node::Rect {
                                rect: Rect::new(lx, pill_y, pill_w, pill_h),
                                fill: if is_sel {
                                    t.bg_elevated()
                                } else {
                                    t.bg_surface()
                                },
                                radius: radius::XS,
                            },
                        );
                        ctx.tree.insert(
                            Some(row_hit),
                            Node::Text {
                                rect: Rect::new(
                                    lx + 5.0,
                                    pill_y + (pill_h - cm.h) / 2.0,
                                    cm.w,
                                    cm.h,
                                ),
                                content: cat.clone(),
                                style: cat_st,
                            },
                        );
                        lx += pill_w + space::XS;
                    }

                    // Right-aligned shortcut hint (13 pt MONO)
                    if !entry.shortcut.is_empty() {
                        let sc_st = TextStyle {
                            family: font::MONO.into(),
                            size: type_size::SM,
                            weight: Weight::Regular,
                            color: if is_sel {
                                t.accent_fg()
                            } else {
                                t.text_tertiary()
                            },
                        };
                        let sm = Node::measure_text(&entry.shortcut, &sc_st);
                        rx -= sm.w;
                        ctx.tree.insert(
                            Some(row_hit),
                            Node::Text {
                                rect: Rect::new(
                                    rx,
                                    row_r.y() + (row_r.h() - sm.h) / 2.0,
                                    sm.w,
                                    sm.h,
                                ),
                                content: entry.shortcut.clone(),
                                style: sc_st,
                            },
                        );
                        rx -= space::XS;
                    }

                    // Command label (13 pt SM)
                    let lbl_st = TextStyle {
                        family: font::SANS.into(),
                        size: type_size::SM,
                        weight: if is_sel {
                            Weight::Semibold
                        } else {
                            Weight::Medium
                        },
                        color: if is_sel {
                            t.accent_fg()
                        } else {
                            t.text_primary()
                        },
                    };
                    let lm = Node::measure_text(&entry.label, &lbl_st);
                    let max_lw = (rx - lx).max(1.0);
                    ctx.tree.insert(
                        Some(row_hit),
                        Node::Text {
                            rect: Rect::new(
                                lx,
                                row_r.y() + (row_r.h() - lm.h) / 2.0,
                                lm.w.min(max_lw),
                                lm.h,
                            ),
                            content: entry.label.clone(),
                            style: lbl_st,
                        },
                    );

                    let pick = on_pick.clone();
                    let st_click = state.clone();
                    let cmd = entry.cmd.clone();
                    ctx.on_click(row_hit, move || {
                        st_click.close();
                        pick(cmd.clone());
                    });

                    ry += row_h;
                }
            }

            ctx.pop();
        });
    }
}

/// Advances or rewinds a palette selection index within `0..len` without overflow.
pub(crate) fn step_selection(cur: usize, len: usize, forward: bool) -> usize {
    if len == 0 {
        return 0;
    }
    if forward {
        let next = cur.saturating_add(1);
        if next >= len { 0 } else { next }
    } else {
        let clamped = cur.min(len - 1);
        if clamped == 0 { len - 1 } else { clamped - 1 }
    }
}

#[cfg(test)]
mod w19_tests {
    use super::*;
    use crate::header::truncate_to_width;
    use crate::wizard::checked_floor_px;
    use pergola::node::TextStyle;

    #[test]
    fn step_selection_handles_usize_max_and_zero_len() {
        assert_eq!(step_selection(usize::MAX, 0, true), 0);
        assert_eq!(step_selection(usize::MAX, 0, false), 0);
        assert_eq!(step_selection(usize::MAX, 5, true), 0);
        assert_eq!(step_selection(0, 5, false), 4);
        assert_eq!(step_selection(2, 5, true), 3);
    }

    #[test]
    fn truncate_to_width_handles_nan_and_wizard_floor_guards_bad_floats() {
        let st = TextStyle {
            family: font::SANS.into(),
            size: 13.0,
            weight: Weight::Regular,
            color: pergola::Color::rgba(0.0, 0.0, 0.0, 1.0),
        };
        assert_eq!(truncate_to_width("Document.pdf", &st, f32::NAN), "");
        assert_eq!(truncate_to_width("Document.pdf", &st, f32::INFINITY), "");
        assert_eq!(checked_floor_px(f32::NAN, 3, 16.0), None);
        assert_eq!(checked_floor_px(300.0, 0, 16.0), None);
        assert_eq!(checked_floor_px(300.0, 3, f32::NAN), Some(0.0));
        assert_eq!(checked_floor_px(30.0, 3, 16.0), Some(10.0));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use crate::wizard::checked_floor_px;

    #[kani::proof]
    fn verify_step_selection_in_bounds() {
        let cur: usize = kani::any();
        let len: usize = kani::any();
        let fwd: bool = kani::any();
        let next = step_selection(cur, len, fwd);
        if len == 0 {
            assert_eq!(next, 0);
        } else {
            assert!(next < len);
        }
    }

    #[kani::proof]
    fn verify_checked_floor_px_non_negative_and_bounded() {
        let total_w: u16 = kani::any();
        let n: u8 = kani::any();
        let min_px: u16 = kani::any();
        let tw = f32::from(total_w);
        let mp = f32::from(min_px);
        if let Some(floor) = checked_floor_px(tw, n as usize, mp) {
            assert!(n > 0);
            assert!(floor.is_finite());
            assert!(floor >= 0.0);
        }
    }

    #[kani::proof]
    fn verify_split_group_bounds() {
        let idx: usize = kani::any();
        kani::assume(idx < 6);
        let char_len: usize = kani::any();
        kani::assume(char_len <= 32);
        let start = idx * 5;
        if start < char_len {
            let end = (start + 5).min(char_len);
            assert!(start < end && end <= char_len);
        }
    }
}
