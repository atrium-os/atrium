//! `VisualPickerGrid` and `PickerCard` (docs/spec/officina-ui.md §4.3.4).
//!
//! Selectable `cols`-column thumbnail grid (`bg_elevated` cards, `1 px
//! border_default`, `2 px accent_mark` ring on selected, `state_hover` overlay,
//! optional `type_size::XS = 11 pt` caption — never `10 pt` `XXS` — and
//! tooltip). Delegates preview rendering to a caller callback so callers can
//! draw cached `Arc<FillParams>` / `Node::Rect` / `Node::Path` / `Glyph`
//! thumbnails cleanly inside popovers or scrollable docks.

use std::rc::Rc;

use crate::event::{Event, Key, KeyEventKind};
use crate::geom::{Rect, Size};
use crate::node::{Node, TextStyle};
use crate::reactive::Mutable;
use crate::theme::{font, radius, space, stroke, type_size, Weight};
use crate::view::{Ctx, View, Widget};
use crate::Color;

/// Height reserved for an optional `type_size::XS` (`11 pt`) caption under a
/// thumbnail card.
pub const PICKER_CAPTION_H: f32 = 16.0;

/// Metadata for one thumbnail card in a [`VisualPickerGrid`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickerCard {
    pub caption: Option<String>,
    pub tooltip: Option<String>,
    pub enabled: bool,
}

impl PickerCard {
    pub fn new() -> Self {
        Self { caption: None, tooltip: None, enabled: true }
    }

    pub fn caption(mut self, text: impl Into<String>) -> Self {
        self.caption = Some(text.into());
        self
    }

    pub fn tooltip(mut self, tip: impl Into<String>) -> Self {
        self.tooltip = Some(tip.into());
        self
    }

    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }
}

impl Default for PickerCard {
    fn default() -> Self {
        Self::new()
    }
}

/// Callback drawing the thumbnail content for card `index` inside `preview_rect`.
pub type PreviewDrawer = Rc<dyn Fn(&mut Ctx, Rect, usize)>;

/// Selectable `cols`-column grid of visual thumbnail cards.
pub struct VisualPickerGrid {
    pub cards: Vec<PickerCard>,
    pub cols: usize,
    pub card_size: Size,
    pub gap: f32,
    pub selected: Option<usize>,
    pub x: f32,
    pub y: f32,
    cursor: Mutable<usize>,
    custom_cursor: bool,
    draw_preview: PreviewDrawer,
    on_select: Option<Rc<dyn Fn(usize)>>,
}

impl VisualPickerGrid {
    pub fn new(
        cards: Vec<PickerCard>,
        cols: usize,
        card_size: Size,
        draw_preview: impl Fn(&mut Ctx, Rect, usize) + 'static,
    ) -> Self {
        Self {
            cards,
            cols: cols.max(1),
            card_size,
            gap: space::XS,
            selected: None,
            x: 0.0,
            y: 0.0,
            cursor: Mutable::new(0),
            custom_cursor: false,
            draw_preview: Rc::new(draw_preview),
            on_select: None,
        }
    }

    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.x = x;
        self.y = y;
        self
    }

    pub fn gap(mut self, gap: f32) -> Self {
        self.gap = gap.max(0.0);
        self
    }

    pub fn selected(mut self, index: Option<usize>) -> Self {
        self.selected = index;
        if !self.custom_cursor {
            if let Some(i) = index {
                self.cursor.set(i);
            }
        }
        self
    }

    /// Persist keyboard focus cursor across frames and trigger dirty redraws
    /// when arrow keys move the cursor.
    pub fn cursor(mut self, cursor: Mutable<usize>) -> Self {
        self.cursor = cursor;
        self.custom_cursor = true;
        self
    }

    pub fn on_select(mut self, f: impl Fn(usize) + 'static) -> Self {
        self.on_select = Some(Rc::new(f));
        self
    }

    fn has_captions(&self) -> bool {
        self.cards.iter().any(|c| c.caption.as_deref().is_some_and(|s| !s.is_empty()))
    }

    fn cell_height(&self) -> f32 {
        if self.has_captions() {
            self.card_size.h + 2.0 + PICKER_CAPTION_H
        } else {
            self.card_size.h
        }
    }

    /// Total bounding size of the grid for its cards, columns, and gap.
    pub fn grid_size(&self) -> Size {
        let cols = self.cols.max(1);
        let rows = self.cards.len().div_ceil(cols).max(1);
        let cell_h = self.cell_height();
        let w = cols as f32 * self.card_size.w + (cols.saturating_sub(1)) as f32 * self.gap;
        let h = rows as f32 * cell_h + (rows.saturating_sub(1)) as f32 * self.gap;
        Size::new(w, h)
    }
}

impl Widget for VisualPickerGrid {
    fn natural_size(&self) -> Size {
        self.grid_size()
    }

    fn framed(mut self, r: Rect) -> Self {
        self.x = r.x();
        self.y = r.y();
        self
    }
}

impl View for VisualPickerGrid {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let t = ctx.theme;
        let cols = self.cols.max(1);
        let cell_h = self.cell_height();
        let total = self.grid_size();
        let container = ctx.push(Node::Rect {
            rect: Rect::new(self.x, self.y, total.w, total.h),
            fill: Color::TRANSPARENT,
            radius: 0.0,
        });
        let focus_visible = ctx.is_focus_visible(container);
        let cursor_idx = self.cursor.get().min(self.cards.len().saturating_sub(1));

        for (i, card) in self.cards.iter().enumerate() {
            let row = i / cols;
            let col = i % cols;
            let cx = self.x + col as f32 * (self.card_size.w + self.gap);
            let cy = self.y + row as f32 * (cell_h + self.gap);
            let cell_r = Rect::new(cx, cy, self.card_size.w, cell_h);
            let thumb_r = Rect::new(cx, cy, self.card_size.w, self.card_size.h);

            let is_selected = self.selected == Some(i);
            let is_cursor = focus_visible && i == cursor_idx;

            // Push `hit` so nodes emitted by `draw_preview` become children of
            // `hit` and pointer hits on thumbnails bubble cleanly to `on_click`.
            let hit = ctx.push(Node::Rect {
                rect: cell_r,
                fill: Color::TRANSPARENT,
                radius: radius::XS,
            });
            let hovered = card.enabled && ctx.is_hovered(hit);
            let pressed = card.enabled && ctx.is_pressed(hit);

            // Outer border: 2 px accent_mark ring when selected, focus_ring on keyboard cursor, else 1 px border_default.
            let (border_w, border_col) = if !card.enabled {
                (stroke::DEFAULT, t.border_default())
            } else if is_selected {
                (2.0, t.accent_mark())
            } else if is_cursor {
                (2.0, t.focus_ring())
            } else if hovered {
                (stroke::DEFAULT, t.border_strong())
            } else {
                (stroke::DEFAULT, t.border_default())
            };
            let card_bg = if !card.enabled {
                t.bg_surface()
            } else {
                let base = if is_selected { t.accent_bg() } else { t.bg_elevated() };
                if pressed {
                    t.state_pressed().over(base)
                } else if hovered {
                    t.state_hover().over(base)
                } else {
                    base
                }
            };

            let edge = ctx.tree.insert(Some(hit), Node::Rect {
                rect: thumb_r,
                fill: border_col,
                radius: radius::XS,
            });
            let inner = Rect::new(
                thumb_r.x() + border_w,
                thumb_r.y() + border_w,
                (thumb_r.w() - 2.0 * border_w).max(1.0),
                (thumb_r.h() - 2.0 * border_w).max(1.0),
            );
            ctx.tree.insert(Some(edge), Node::Rect {
                rect: inner,
                fill: card_bg,
                radius: (radius::XS - border_w).max(0.0),
            });

            // Delegate preview drawing inside a padded preview rect (children of `hit`).
            let pad = 3.0;
            let preview_r = Rect::new(
                inner.x() + pad,
                inner.y() + pad,
                (inner.w() - 2.0 * pad).max(1.0),
                (inner.h() - 2.0 * pad).max(1.0),
            );
            (self.draw_preview)(ctx, preview_r, i);

            // Optional 11 pt (`type_size::XS`) caption below the card — never 10 pt `XXS`.
            if let Some(cap) = card.caption.as_deref().filter(|s| !s.is_empty()) {
                let cap_col = if !card.enabled {
                    t.text_disabled()
                } else if is_selected {
                    t.text_primary()
                } else {
                    t.text_secondary()
                };
                let style = TextStyle {
                    family: font::SANS.into(),
                    size: type_size::XS,
                    weight: if is_selected { Weight::Medium } else { Weight::Regular },
                    color: cap_col,
                };
                let m = Node::measure_text(cap, &style);
                let cap_y = thumb_r.y() + thumb_r.h() + 2.0 + (PICKER_CAPTION_H - m.h) / 2.0;
                let cap_x = cx + ((self.card_size.w - m.w) / 2.0).max(0.0);
                ctx.tree.insert(Some(hit), Node::Text {
                    rect: Rect::new(cap_x, cap_y, m.w.min(self.card_size.w), m.h),
                    content: cap.to_string(),
                    style,
                });
            }

            ctx.pop();

            if card.enabled {
                let on_sel = self.on_select.clone();
                let cursor = self.cursor.clone();
                ctx.on_click(hit, move || {
                    cursor.set(i);
                    if let Some(f) = &on_sel {
                        f(i);
                    }
                });
            }
            if let Some(tip) = &card.tooltip {
                ctx.tooltip(hit, tip.clone());
            }
        }

        ctx.pop();

        if !self.cards.is_empty() {
            ctx.focusable(container);
            let n = self.cards.len();
            let enabled: Vec<bool> = self.cards.iter().map(|c| c.enabled).collect();
            let cursor = self.cursor.clone();
            let on_sel = self.on_select.clone();
            ctx.on_key(container, move |ev| {
                let Event::Key { kind, key, chars, .. } = ev else { return };
                if !kind.pressed() {
                    return;
                }
                let cur = cursor.get().min(n - 1);
                match key {
                    Key::Right => cursor.set((cur + 1) % n),
                    Key::Left => cursor.set((cur + n - 1) % n),
                    Key::Down => cursor.set((cur + cols).min(n - 1)),
                    Key::Up => cursor.set(cur.saturating_sub(cols)),
                    Key::Enter if *kind == KeyEventKind::Down => {
                        if enabled.get(cur).copied().unwrap_or(false) {
                            if let Some(f) = &on_sel {
                                f(cur);
                            }
                        }
                    }
                    Key::Char if *kind == KeyEventKind::Down && chars == " " => {
                        if enabled.get(cur).copied().unwrap_or(false) {
                            if let Some(f) = &on_sel {
                                f(cur);
                            }
                        }
                    }
                    _ => {}
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::event::Modifiers;
    use crate::geom::Point;
    use crate::theme::Semantic;
    use std::cell::Cell;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    fn click(app: &mut App<impl View>, x: f32, y: f32) {
        app.handle_event(Event::PointerDown { at: Point::new(x, y) });
        app.handle_event(Event::PointerUp { at: Point::new(x, y) });
        app.tick();
    }

    #[test]
    fn visual_picker_grid_selects_by_click_and_persistent_keyboard_cursor_with_11pt_captions() {
        let dirty = Arc::new(AtomicBool::new(true));
        let cursor = Mutable::with_dirty(0usize, dirty.clone());
        let picked = Rc::new(Cell::new(None));

        struct Harness(Mutable<usize>, Rc<Cell<Option<usize>>>);
        impl View for Harness {
            fn render(&self, ctx: &mut Ctx) {
                let cards = vec![
                    PickerCard::new().caption("Rect").tooltip("Rectangle"),
                    PickerCard::new().caption("Oval").tooltip("Ellipse"),
                    PickerCard::new().caption("Diamond").enabled(false),
                    PickerCard::new().caption("Cloud").tooltip("Cloud"),
                ];
                let p = self.1.clone();
                VisualPickerGrid::new(cards, 2, Size::new(48.0, 44.0), |ctx, r, _i| {
                    ctx.add(Node::Rect { rect: r, fill: ctx.theme.border_strong(), radius: 2.0 });
                })
                .at(10.0, 10.0)
                .gap(6.0)
                .selected(Some(0))
                .cursor(self.0.clone())
                .on_select(move |i| p.set(Some(i)))
                .render(ctx);
            }
        }

        let mut app = App::new_with_flag(Harness(cursor.clone(), picked.clone()), dirty);
        app.set_theme(Semantic::DARK);
        app.tick();

        // Verify all captions use type_size::XS (11 pt), never 10 pt XXS.
        let captions: Vec<f32> = app.tree().iter().filter_map(|(_, n)| match n {
            Node::Text { style, .. } => Some(style.size),
            _ => None,
        }).collect();
        assert_eq!(captions.len(), 4);
        assert!(captions.iter().all(|&s| (s - type_size::XS).abs() < 0.01), "captions must be 11pt XS: {captions:?}");

        // Click second card (row 0, col 1: x = 10 + 48 + 6 = 64..112, y = 10..54).
        click(&mut app, 80.0, 30.0);
        assert_eq!(picked.get(), Some(1));
        assert_eq!(cursor.get(), 1);

        // Disabled card (row 1, col 0) suppresses clicks.
        let row1_y = 10.0 + 44.0 + 2.0 + PICKER_CAPTION_H + 6.0 + 20.0;
        click(&mut app, 30.0, row1_y);
        assert_eq!(picked.get(), Some(1), "disabled card must not trigger on_select");

        // Reset cursor to 0, Tab focuses grid, Right moves 0 -> 1, force re-render to verify cursor & focus ring persist.
        cursor.set(0);
        app.tick();
        app.handle_event(Event::Key { kind: KeyEventKind::Down, key: Key::Tab, modifiers: Modifiers::default(), chars: String::new() });
        app.tick();
        app.handle_event(Event::Key { kind: KeyEventKind::Down, key: Key::Right, modifiers: Modifiers::default(), chars: String::new() });
        assert!(app.is_dirty(), "arrow key must mark App dirty");
        app.tick();
        app.invalidate();
        app.tick();
        assert_eq!(cursor.get(), 1);
        let focus_col = app.theme.focus_ring();
        let focused_cards: Vec<Rect> = app.tree().iter().filter_map(|(_, n)| match n {
            Node::Rect { rect, fill, .. } if *fill == focus_col => Some(*rect),
            _ => None,
        }).collect();
        assert!(
            focused_cards.iter().any(|r| (r.x() - 64.0).abs() < 0.5),
            "focus ring must appear on card 1 (x=64) after Right + re-render, got {focused_cards:?}"
        );

        // Down moves 1 -> 3 (Cloud); Enter picks 3.
        app.handle_event(Event::Key { kind: KeyEventKind::Down, key: Key::Down, modifiers: Modifiers::default(), chars: String::new() });
        app.tick();
        assert_eq!(cursor.get(), 3);
        app.handle_event(Event::Key { kind: KeyEventKind::Down, key: Key::Enter, modifiers: Modifiers::default(), chars: String::new() });
        app.tick();
        assert_eq!(picked.get(), Some(3));
    }
}
