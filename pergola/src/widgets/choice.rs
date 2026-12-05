//! Choice controls (visual language rev. 2 §14.2): `Checkbox`, `RadioGroup`,
//! `Toggle`, `Segmented` and `Tabs`.
//!
//! Each holds its value in a `Mutable` the app owns. A click or Space
//! changes it; a group (radios, segments, tabs) is one Tab stop and its
//! arrows move the choice (§14.3). Every control draws the same nodes in
//! every state, so ids stay stable, and shows the §14.1 focus ring only for
//! keyboard focus. Placement is absolute (`.at`), like `Button`.

use std::rc::Rc;

use crate::event::{Event, Key, KeyEventKind};
use crate::geom::Rect;
use crate::node::{Node, NodeId, TextStyle};
use crate::reactive::Mutable;
use crate::theme::{font, radius, size, space, stroke, type_size, Weight};
use crate::view::{Ctx, View};
use crate::Color;

/// Box and circle side (rev. 2 §14.2).
pub const BOX: f32 = 16.0;
/// Gap from a box to its label.
pub const LABEL_GAP: f32 = space::XS;
/// Toggle track.
pub const TOGGLE_W: f32 = 32.0;
pub const TOGGLE_H: f32 = 18.0;
pub const TOGGLE_THUMB: f32 = 14.0;
/// The radio's dot.
pub const RADIO_DOT: f32 = 6.0;
/// Tabs: gap between labels, and the selected tab's bar.
pub const TAB_GAP: f32 = space::MD;
pub const TAB_BAR: f32 = 2.0;
/// Space between radio rows.
pub const RADIO_ROW_GAP: f32 = space::XS;

pub type Changed<T> = Rc<dyn Fn(T)>;

/// A size above at the system text size: a box grows with its label
/// (resolution-independence.md §6.2).
fn em(pt: f32) -> f32 { size::em(pt) }

fn inflate(r: Rect, d: f32) -> Rect {
    Rect::new(r.x() - d, r.y() - d, r.w() + 2.0 * d, r.h() + 2.0 * d)
}

fn label_style(color: Color, sz: f32) -> TextStyle {
    TextStyle { family: font::SANS.into(), size: sz, weight: Weight::Medium, color }
}

/// The focus halo and ring around `r` (§14.1): emitted always, coloured
/// only while `on`. Returns their ids so a caller can colour them later.
fn focus_ring(ctx: &mut Ctx, r: Rect, rad: f32) -> (NodeId, NodeId) {
    let halo = ctx.add(Node::Rect { rect: inflate(r, 3.0), fill: Color::TRANSPARENT, radius: rad + 3.0 });
    let ring = ctx.add(Node::Rect { rect: inflate(r, 1.0), fill: Color::TRANSPARENT, radius: rad + 1.0 });
    (halo, ring)
}

fn light_ring(ctx: &mut Ctx, (halo, ring): (NodeId, NodeId)) {
    let t = ctx.theme;
    if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(halo) {
        *fill = t.accent_bg();
    }
    if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(ring) {
        *fill = t.focus_ring();
    }
}

fn set_fill(ctx: &mut Ctx, id: NodeId, c: Color) {
    if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(id) {
        *fill = c;
    }
}

fn is_space(ev: &Event) -> bool {
    matches!(ev, Event::Key { kind: KeyEventKind::Down, key: Key::Char, chars, modifiers } if chars == " " && !modifiers.ctrl && !modifiers.meta)
}

/// Arrow keys as a step through a group: -1, +1, or none.
fn arrow(ev: &Event) -> Option<isize> {
    match ev {
        Event::Key { kind: KeyEventKind::Down | KeyEventKind::Repeat, key: Key::Left | Key::Up, .. } => Some(-1),
        Event::Key { kind: KeyEventKind::Down | KeyEventKind::Repeat, key: Key::Right | Key::Down, .. } => Some(1),
        _ => None,
    }
}

// ── Checkbox ────────────────────────────────────────────────────────────

/// A checkbox's value: `Mixed` shows a bar, for a parent of mixed children;
/// a click on it checks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    Off,
    On,
    Mixed,
}

pub struct Checkbox {
    pub value: Mutable<Check>,
    pub label: String,
    pub enabled: bool,
    pub x: f32,
    pub y: f32,
    on_change: Option<Changed<Check>>,
}

impl Checkbox {
    pub fn new(value: Mutable<Check>, label: impl Into<String>) -> Self {
        Self { value, label: label.into(), enabled: true, x: 0.0, y: 0.0, on_change: None }
    }
    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.x = x;
        self.y = y;
        self
    }
    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }
    pub fn on_change(mut self, f: impl Fn(Check) + 'static) -> Self {
        self.on_change = Some(Rc::new(f));
        self
    }
}

/// Box plus label, one hit target (§14.2: the label is part of it).
fn box_and_label(ctx: &mut Ctx, x: f32, y: f32, label: &str, round: bool, enabled: bool) -> (NodeId, Rect, (NodeId, NodeId), NodeId) {
    let t = ctx.theme;
    let color = if enabled { t.text_primary() } else { t.text_disabled() };
    let ls = Node::measure_text(label, &label_style(color, type_size::MD));
    let h = em(BOX).max(ls.h);
    let hit = Rect::new(x, y, em(BOX) + LABEL_GAP + ls.w, h);
    let bx = Rect::new(x, y + (h - em(BOX)) / 2.0, em(BOX), em(BOX));
    let rad = if round { em(BOX) / 2.0 } else { radius::XS };
    let ring = focus_ring(ctx, bx, rad);
    // The hit target: transparent, the whole box and label.
    let target = ctx.add(Node::Rect { rect: hit, fill: Color::TRANSPARENT, radius: 0.0 });
    let edge = ctx.tree.insert(Some(target), Node::Rect { rect: bx, fill: t.border_control(), radius: rad });
    ctx.tree.insert(Some(target), Node::Text {
        rect: Rect::new(x + em(BOX) + LABEL_GAP, y + (h - ls.h) / 2.0, ls.w, ls.h),
        content: label.into(),
        style: label_style(color, type_size::MD),
    });
    (target, bx, ring, edge)
}

impl View for Checkbox {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let t = ctx.theme;
        let v = self.value.get();
        let (target, bx, ring, edge) = box_and_label(ctx, self.x, self.y, &self.label, false, self.enabled);
        let on = v != Check::Off;
        let hovered = ctx.is_hovered(target) && self.enabled;
        let pressed = ctx.is_pressed(target) && self.enabled;
        // The box: edge (or the fill, when on), then the inside.
        let fill = if !self.enabled {
            t.bg_surface()
        } else if on {
            if pressed { t.accent_fill_pressed() } else if hovered { t.accent_fill_hover() } else { t.accent_fill() }
        } else {
            let base = t.bg_canvas();
            if pressed { t.state_pressed().over(base) } else if hovered { t.state_hover().over(base) } else { base }
        };
        set_fill(ctx, edge, if on && self.enabled { fill } else if self.enabled { t.border_control() } else { t.border_default() });
        ctx.tree.insert(Some(edge), Node::Rect { rect: inflate(bx, -stroke::DEFAULT), fill, radius: radius::XS - stroke::DEFAULT });
        // The mark: a check (two strokes) or the mixed bar, clear when off.
        let mark = if on { t.text_on_accent() } else { Color::TRANSPARENT };
        let (cx, cy) = (bx.x(), bx.y());
        let (check, bar) = match v {
            Check::On => (mark, Color::TRANSPARENT),
            Check::Mixed => (Color::TRANSPARENT, mark),
            Check::Off => (Color::TRANSPARENT, Color::TRANSPARENT),
        };
        let u = em(1.0);
        ctx.tree.insert(Some(edge), Node::Path { p0: (cx + 4.0 * u, cy + 8.3 * u), p1: (cx + 6.7 * u, cy + 11.0 * u), width: 1.6 * u, color: check });
        ctx.tree.insert(Some(edge), Node::Path { p0: (cx + 6.7 * u, cy + 11.0 * u), p1: (cx + 12.0 * u, cy + 5.0 * u), width: 1.6 * u, color: check });
        ctx.tree.insert(Some(edge), Node::Rect { rect: Rect::new(cx + 4.0 * u, cy + 7.0 * u, 8.0 * u, 2.0 * u), fill: bar, radius: u });
        if ctx.is_focus_visible(target) {
            light_ring(ctx, ring);
        }
        if !self.enabled {
            return;
        }
        let flip = {
            let value = self.value.clone();
            let cb = self.on_change.clone();
            move || {
                let next = if value.get() == Check::On { Check::Off } else { Check::On };
                value.set(next);
                if let Some(f) = &cb {
                    f(next);
                }
            }
        };
        let f = flip.clone();
        ctx.on_click(target, move || f());
        ctx.focusable(target);
        ctx.on_key(target, move |ev| {
            if is_space(ev) {
                flip();
            }
        });
    }
}

// ── Toggle ──────────────────────────────────────────────────────────────

pub struct Toggle {
    pub value: Mutable<bool>,
    pub label: String,
    pub enabled: bool,
    pub x: f32,
    pub y: f32,
    on_change: Option<Changed<bool>>,
}

impl Toggle {
    pub fn new(value: Mutable<bool>, label: impl Into<String>) -> Self {
        Self { value, label: label.into(), enabled: true, x: 0.0, y: 0.0, on_change: None }
    }
    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.x = x;
        self.y = y;
        self
    }
    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }
    pub fn on_change(mut self, f: impl Fn(bool) + 'static) -> Self {
        self.on_change = Some(Rc::new(f));
        self
    }
}

impl View for Toggle {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let t = ctx.theme;
        let on = self.value.get();
        let color = if self.enabled { t.text_primary() } else { t.text_disabled() };
        let ls = Node::measure_text(&self.label, &label_style(color, type_size::MD));
        let h = em(TOGGLE_H).max(ls.h);
        let track = Rect::new(self.x, self.y + (h - em(TOGGLE_H)) / 2.0, em(TOGGLE_W), em(TOGGLE_H));
        let ring = focus_ring(ctx, track, em(TOGGLE_H) / 2.0);
        let target = ctx.add(Node::Rect {
            rect: Rect::new(self.x, self.y, em(TOGGLE_W) + LABEL_GAP + ls.w, h),
            fill: Color::TRANSPARENT,
            radius: 0.0,
        });
        let hovered = ctx.is_hovered(target) && self.enabled;
        let (edge, inside, thumb) = match (on, self.enabled) {
            (_, false) => (t.border_default(), t.bg_surface(), t.border_default()),
            (true, true) => {
                let f = if hovered { t.accent_fill_hover() } else { t.accent_fill() };
                (f, f, t.text_on_accent())
            }
            (false, true) => {
                let base = t.bg_canvas();
                (t.border_control(), if hovered { t.state_hover().over(base) } else { base }, t.border_control())
            }
        };
        let e = ctx.tree.insert(Some(target), Node::Rect { rect: track, fill: edge, radius: em(TOGGLE_H) / 2.0 });
        ctx.tree.insert(Some(e), Node::Rect { rect: inflate(track, -stroke::DEFAULT), fill: inside, radius: em(TOGGLE_H) / 2.0 - stroke::DEFAULT });
        let inset = (em(TOGGLE_H) - em(TOGGLE_THUMB)) / 2.0;
        let tx = if on { track.x() + em(TOGGLE_W) - inset - em(TOGGLE_THUMB) } else { track.x() + inset };
        ctx.tree.insert(Some(e), Node::Rect { rect: Rect::new(tx, track.y() + inset, em(TOGGLE_THUMB), em(TOGGLE_THUMB)), fill: thumb, radius: em(TOGGLE_THUMB) / 2.0 });
        ctx.tree.insert(Some(target), Node::Text {
            rect: Rect::new(self.x + em(TOGGLE_W) + LABEL_GAP, self.y + (h - ls.h) / 2.0, ls.w, ls.h),
            content: self.label.clone(),
            style: label_style(color, type_size::MD),
        });
        if ctx.is_focus_visible(target) {
            light_ring(ctx, ring);
        }
        if !self.enabled {
            return;
        }
        let flip = {
            let value = self.value.clone();
            let cb = self.on_change.clone();
            move || {
                let next = !value.get();
                value.set(next);
                if let Some(f) = &cb {
                    f(next);
                }
            }
        };
        let f = flip.clone();
        ctx.on_click(target, move || f());
        ctx.focusable(target);
        ctx.on_key(target, move |ev| {
            if is_space(ev) {
                flip();
            }
        });
    }
}

// ── Groups: radios, segments, tabs ──────────────────────────────────────

/// Arrows and Space on a group that is one focus stop.
fn group_keys(ctx: &mut Ctx, id: NodeId, value: Mutable<usize>, n: usize, cb: Option<Changed<usize>>) {
    if n == 0 {
        return;
    }
    ctx.focusable(id);
    ctx.on_key(id, move |ev| {
        if let Some(step) = arrow(ev) {
            let next = (value.get() as isize + step).rem_euclid(n as isize) as usize;
            value.set(next);
            if let Some(f) = &cb {
                f(next);
            }
        }
    });
}

fn pick(value: &Mutable<usize>, i: usize, cb: &Option<Changed<usize>>) -> impl Fn() + 'static {
    let value = value.clone();
    let cb = cb.clone();
    move || {
        value.set(i);
        if let Some(f) = &cb {
            f(i);
        }
    }
}

/// Radios in a column; `value` is the chosen index.
pub struct RadioGroup {
    pub value: Mutable<usize>,
    pub labels: Vec<String>,
    pub x: f32,
    pub y: f32,
    on_change: Option<Changed<usize>>,
}

impl RadioGroup {
    pub fn new(value: Mutable<usize>, labels: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self { value, labels: labels.into_iter().map(Into::into).collect(), x: 0.0, y: 0.0, on_change: None }
    }
    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.x = x;
        self.y = y;
        self
    }
    pub fn on_change(mut self, f: impl Fn(usize) + 'static) -> Self {
        self.on_change = Some(Rc::new(f));
        self
    }
}

impl View for RadioGroup {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let t = ctx.theme;
        let chosen = self.value.get();
        let row_h = em(BOX).max(Node::measure_text("Mg", &label_style(t.text_primary(), type_size::MD)).h);
        let total = Rect::new(self.x, self.y, 0.0, self.labels.len() as f32 * (row_h + RADIO_ROW_GAP));
        let group = ctx.add(Node::Rect { rect: total, fill: Color::TRANSPARENT, radius: 0.0 });
        let visible = ctx.is_focus_visible(group);
        for (i, label) in self.labels.iter().enumerate() {
            let y = self.y + i as f32 * (row_h + RADIO_ROW_GAP);
            let (target, bx, ring, edge) = box_and_label(ctx, self.x, y, label, true, true);
            let on = i == chosen;
            let hovered = ctx.is_hovered(target);
            let base = t.bg_canvas();
            let fill = if on { t.accent_fill() } else if hovered { t.state_hover().over(base) } else { base };
            if on {
                set_fill(ctx, edge, fill);
            }
            ctx.tree.insert(Some(edge), Node::Rect { rect: inflate(bx, -stroke::DEFAULT), fill, radius: em(BOX) / 2.0 - stroke::DEFAULT });
            let c = (em(BOX) - em(RADIO_DOT)) / 2.0;
            ctx.tree.insert(Some(edge), Node::Rect {
                rect: Rect::new(bx.x() + c, bx.y() + c, em(RADIO_DOT), em(RADIO_DOT)),
                fill: if on { t.text_on_accent() } else { Color::TRANSPARENT },
                radius: em(RADIO_DOT) / 2.0,
            });
            // The ring sits on the chosen radio while the group has it.
            if visible && on {
                light_ring(ctx, ring);
            }
            ctx.on_click(target, pick(&self.value, i, &self.on_change));
        }
        group_keys(ctx, group, self.value.clone(), self.labels.len(), self.on_change.clone());
    }
}

/// One segment inside a [`Segmented`] control (label, icon, or icon+label,
/// with optional tooltip and multi-select active state).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentItem {
    pub label: Option<String>,
    pub icon: Option<char>,
    pub tooltip: Option<String>,
    pub active: bool,
}

impl SegmentItem {
    pub fn label(label: impl Into<String>) -> Self {
        Self { label: Some(label.into()), icon: None, tooltip: None, active: false }
    }
    pub fn icon(icon: char) -> Self {
        Self { label: None, icon: Some(icon), tooltip: None, active: false }
    }
    pub fn icon_label(icon: char, label: impl Into<String>) -> Self {
        Self { label: Some(label.into()), icon: Some(icon), tooltip: None, active: false }
    }
    pub fn tooltip(mut self, tip: impl Into<String>) -> Self {
        self.tooltip = Some(tip.into());
        self
    }
    pub fn active(mut self, on: bool) -> Self {
        self.active = on;
        self
    }
}

pub type ToggleHandler = Rc<dyn Fn(usize, bool)>;

/// A segmented control: equal segments on a `bg-surface` track.
///
/// Supports radio selection (`Segmented::new`, `Segmented::items`) and
/// independent multi-select toggle groups (`Segmented::multi`,
/// `Segmented::multi_state`, e.g. `B | I | U | S`).
pub struct Segmented {
    pub value: Mutable<usize>,
    pub labels: Vec<String>,
    pub items: Vec<SegmentItem>,
    pub rect: Rect,
    pub multi: bool,
    pub enabled: bool,
    pub icon_size: Option<f32>,
    multi_values: Option<Mutable<Vec<bool>>>,
    on_change: Option<Changed<usize>>,
    on_toggle: Option<ToggleHandler>,
}

impl Segmented {
    pub fn new(value: Mutable<usize>, labels: impl IntoIterator<Item = impl Into<String>>) -> Self {
        let labels: Vec<String> = labels.into_iter().map(Into::into).collect();
        let items = labels.iter().cloned().map(SegmentItem::label).collect();
        Self {
            value,
            labels,
            items,
            rect: Rect::new(0.0, 0.0, 0.0, size::button_height()),
            multi: false,
            enabled: true,
            icon_size: None,
            multi_values: None,
            on_change: None,
            on_toggle: None,
        }
    }
    /// Radio segmented control with rich [`SegmentItem`]s (icons, labels, tooltips).
    pub fn items(value: Mutable<usize>, items: impl IntoIterator<Item = SegmentItem>) -> Self {
        let items: Vec<SegmentItem> = items.into_iter().collect();
        let labels = items.iter().map(|it| it.label.clone().unwrap_or_default()).collect();
        Self {
            value,
            labels,
            items,
            rect: Rect::new(0.0, 0.0, 0.0, size::button_height()),
            multi: false,
            enabled: true,
            icon_size: None,
            multi_values: None,
            on_change: None,
            on_toggle: None,
        }
    }
    /// Independent multi-select toggle group driven by each item's `.active(bool)`
    /// flag and `.on_toggle(|index, next_active| ...)`.
    pub fn multi(items: impl IntoIterator<Item = SegmentItem>) -> Self {
        let mut s = Self::items(Mutable::new(0), items);
        s.multi = true;
        s
    }
    /// Independent multi-select toggle group backed by a `Mutable<Vec<bool>>`.
    pub fn multi_state(values: Mutable<Vec<bool>>, items: impl IntoIterator<Item = SegmentItem>) -> Self {
        let mut s = Self::multi(items);
        s.multi_values = Some(values);
        s
    }
    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.rect.origin.x = x;
        self.rect.origin.y = y;
        self
    }
    pub fn width(mut self, w: f32) -> Self {
        self.rect.size.w = w;
        self
    }
    pub fn height(mut self, h: f32) -> Self {
        self.rect.size.h = h;
        self
    }
    /// Compact height (`size::button_height_compact()`, `24 pt` at 100%).
    pub fn compact(mut self) -> Self {
        self.rect.size.h = size::button_height_compact();
        self
    }
    /// Pin icon glyph size (`14.0` / `16.0` / `20.0`).
    pub fn icon_size(mut self, sz: f32) -> Self {
        self.icon_size = Some(sz);
        self
    }
    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }
    pub fn on_change(mut self, f: impl Fn(usize) + 'static) -> Self {
        self.on_change = Some(Rc::new(f));
        self
    }
    pub fn on_toggle(mut self, f: impl Fn(usize, bool) + 'static) -> Self {
        self.on_toggle = Some(Rc::new(f));
        self
    }
    pub(crate) fn resolved_icon_size(&self) -> f32 {
        self.icon_size.unwrap_or_else(|| {
            if self.rect.h() > 0.0 && self.rect.h() <= size::button_height_compact() + 1.0 {
                14.0
            } else {
                16.0
            }
        })
    }
    pub(crate) fn effective_items(&self) -> Vec<SegmentItem> {
        if self.items.len() == self.labels.len() && !self.items.is_empty() {
            self.items.clone()
        } else {
            self.labels.iter().cloned().map(SegmentItem::label).collect()
        }
    }
}

impl View for Segmented {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let t = ctx.theme;
        let items = self.effective_items();
        let n = items.len().max(1);
        let chosen = self.value.get();
        let multi_snapshot = self.multi_values.as_ref().map(|m| m.get_cloned());
        let inset = 2.0;
        let mut r = self.rect;
        if r.size.h <= 0.0 {
            r.size.h = size::button_height();
        }
        r.size.w = self.natural_width();
        let ring = focus_ring(ctx, r, radius::SM);
        let seg_w = (r.w() - inset * 2.0 - inset * (n as f32 - 1.0)) / n as f32;
        // Emit per-segment focus rings before `track` so segments stay above them for hit-testing.
        let seg_rings: Vec<(NodeId, NodeId)> = if self.multi {
            (0..items.len())
                .map(|i| {
                    let s = Rect::new(r.x() + inset + i as f32 * (seg_w + inset), r.y() + inset, seg_w, r.h() - inset * 2.0);
                    focus_ring(ctx, s, radius::SM - 1.0)
                })
                .collect()
        } else {
            Vec::new()
        };
        // The track: a `border-default` edge round a `bg-surface` fill, so
        // it shows on a `bg-surface` page too.
        let track = ctx.add(Node::Rect { rect: r, fill: t.border_default(), radius: radius::SM });
        ctx.tree.insert(Some(track), Node::Rect { rect: inflate(r, -stroke::DEFAULT), fill: t.bg_surface(), radius: radius::SM - stroke::DEFAULT });
        let icon_sz = self.resolved_icon_size();
        for (i, item) in items.iter().enumerate() {
            let s = Rect::new(r.x() + inset + i as f32 * (seg_w + inset), r.y() + inset, seg_w, r.h() - inset * 2.0);
            let on = if self.multi {
                multi_snapshot.as_ref().and_then(|v| v.get(i).copied()).unwrap_or(item.active)
            } else {
                i == chosen
            };
            let seg_ring = seg_rings.get(i).copied();
            let edge_fill = if !self.enabled {
                if on { t.border_default() } else { Color::TRANSPARENT }
            } else if on {
                t.accent_mark()
            } else {
                Color::TRANSPARENT
            };
            let edge = ctx.tree.insert(Some(track), Node::Rect { rect: s, fill: edge_fill, radius: radius::SM - 1.0 });
            let hovered = self.enabled && ctx.is_hovered(edge);
            let pressed = self.enabled && ctx.is_pressed(edge);
            let body = if !self.enabled {
                if on { t.bg_surface() } else { Color::TRANSPARENT }
            } else if on {
                let base = t.accent_bg();
                if pressed { t.state_pressed().over(base) } else if hovered { t.state_hover().over(base) } else { base }
            } else if pressed {
                t.state_pressed()
            } else if hovered {
                t.state_hover()
            } else {
                Color::TRANSPARENT
            };
            ctx.tree.insert(Some(edge), Node::Rect { rect: inflate(s, -stroke::DEFAULT), fill: body, radius: radius::SM - 2.0 });
            let color = if !self.enabled {
                t.text_disabled()
            } else if on {
                t.accent_fg()
            } else {
                t.text_secondary()
            };

            let icon_part = item.icon.map(|ch| {
                let st = TextStyle { family: font::ICONS.into(), size: icon_sz, weight: Weight::Regular, color };
                let sz = Node::measure_text(&ch.to_string(), &st);
                (ch, st, sz)
            });
            let label_part = item.label.as_deref().filter(|l| !l.is_empty()).map(|l| {
                let st = label_style(color, type_size::SM);
                let sz = Node::measure_text(l, &st);
                (l, st, sz)
            });
            let gap = if icon_part.is_some() && label_part.is_some() { space::XXS } else { 0.0 };
            let total_w = icon_part.as_ref().map_or(0.0, |p| p.2.w)
                + gap
                + label_part.as_ref().map_or(0.0, |p| p.2.w);
            let mut x = s.x() + (s.w() - total_w) / 2.0;
            if let Some((ch, st, sz)) = icon_part {
                ctx.tree.insert(Some(edge), Node::Text {
                    rect: Rect::new(x, s.y() + (s.h() - sz.h) / 2.0, sz.w, sz.h),
                    content: ch.to_string(),
                    style: st,
                });
                x += sz.w + gap;
            }
            if let Some((l, st, sz)) = label_part {
                ctx.tree.insert(Some(edge), Node::Text {
                    rect: Rect::new(x, s.y() + (s.h() - sz.h) / 2.0, sz.w, sz.h),
                    content: l.to_string(),
                    style: st,
                });
            }

            if let Some(sr) = seg_ring {
                if self.enabled && ctx.is_focus_visible(edge) {
                    light_ring(ctx, sr);
                }
            }
            if self.enabled {
                if self.multi {
                    let mv = self.multi_values.clone();
                    let cb = self.on_toggle.clone();
                    let next = !on;
                    ctx.on_click(edge, move || {
                        if let Some(vals) = &mv {
                            let mut v = vals.get_cloned();
                            if i < v.len() {
                                v[i] = !v[i];
                                let cur = v[i];
                                vals.set(v);
                                if let Some(f) = &cb {
                                    f(i, cur);
                                }
                                return;
                            }
                        }
                        if let Some(f) = &cb {
                            f(i, next);
                        }
                    });
                    ctx.focusable(edge);
                } else {
                    ctx.on_click(edge, pick(&self.value, i, &self.on_change));
                }
            }
            if let Some(tip) = &item.tooltip {
                ctx.tooltip(edge, tip.clone());
            }
        }
        if !self.multi {
            if self.enabled && ctx.is_focus_visible(track) {
                light_ring(ctx, ring);
            }
            if self.enabled {
                group_keys(ctx, track, self.value.clone(), items.len(), self.on_change.clone());
            }
        }
    }
}

/// One tab inside a [`Tabs`] strip, with optional leading icon, contextual
/// accent styling, and tooltip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabItem {
    pub label: String,
    pub icon: Option<char>,
    pub contextual: bool,
    pub tooltip: Option<String>,
}

impl TabItem {
    pub fn new(label: impl Into<String>) -> Self {
        Self { label: label.into(), icon: None, contextual: false, tooltip: None }
    }
    /// A contextual tab (e.g. `Table`, `Chart`, `Image`): rendered with a
    /// subtle `accent_bg()` pill and `accent_fg()` label.
    pub fn contextual(label: impl Into<String>) -> Self {
        Self { label: label.into(), icon: None, contextual: true, tooltip: None }
    }
    pub fn icon(mut self, ch: char) -> Self {
        self.icon = Some(ch);
        self
    }
    pub fn tooltip(mut self, tip: impl Into<String>) -> Self {
        self.tooltip = Some(tip.into());
        self
    }
}

/// Tabs in a panel: labels `TAB_GAP` apart, a `TAB_BAR` accent bar under
/// the chosen one, and a hairline under the row.
pub struct Tabs {
    pub value: Mutable<usize>,
    pub labels: Vec<String>,
    pub items: Vec<TabItem>,
    pub rect: Rect,
    pub compact: bool,
    pub icon_size: Option<f32>,
    on_change: Option<Changed<usize>>,
    on_double_click: Option<Changed<usize>>,
}

impl Tabs {
    pub fn new(value: Mutable<usize>, labels: impl IntoIterator<Item = impl Into<String>>) -> Self {
        let labels: Vec<String> = labels.into_iter().map(Into::into).collect();
        let items = labels.iter().cloned().map(TabItem::new).collect();
        Self {
            value,
            labels,
            items,
            rect: Rect::new(0.0, 0.0, 0.0, size::button_height()),
            compact: false,
            icon_size: None,
            on_change: None,
            on_double_click: None,
        }
    }
    /// Tabs with optional leading icons, contextual accent styling, and tooltips.
    pub fn items(value: Mutable<usize>, items: impl IntoIterator<Item = TabItem>) -> Self {
        let items: Vec<TabItem> = items.into_iter().collect();
        let labels = items.iter().map(|it| it.label.clone()).collect();
        Self {
            value,
            labels,
            items,
            rect: Rect::new(0.0, 0.0, 0.0, size::button_height()),
            compact: false,
            icon_size: None,
            on_change: None,
            on_double_click: None,
        }
    }
    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.rect.origin.x = x;
        self.rect.origin.y = y;
        self
    }
    pub fn width(mut self, w: f32) -> Self {
        self.rect.size.w = w;
        self
    }
    pub fn height(mut self, h: f32) -> Self {
        self.rect.size.h = h;
        self
    }
    /// Compact ribbon/inspector tabs (`32 pt` height, `type_size::SM = 13 pt` labels).
    pub fn compact(mut self) -> Self {
        self.compact = true;
        self.rect.size.h = size::em(size::TITLE_BAR);
        self
    }
    pub fn icon_size(mut self, sz: f32) -> Self {
        self.icon_size = Some(sz);
        self
    }
    pub fn on_change(mut self, f: impl Fn(usize) + 'static) -> Self {
        self.on_change = Some(Rc::new(f));
        self
    }
    /// Called when a tab is double-clicked (e.g. Ribbon fold/unfold).
    pub fn on_double_click(mut self, f: impl Fn(usize) + 'static) -> Self {
        self.on_double_click = Some(Rc::new(f));
        self
    }
    pub(crate) fn label_font_size(&self) -> f32 {
        if self.compact { type_size::SM } else { type_size::MD }
    }
    pub(crate) fn resolved_icon_size(&self) -> f32 {
        self.icon_size.unwrap_or(if self.compact { 14.0 } else { 16.0 })
    }
    pub(crate) fn effective_items(&self) -> Vec<TabItem> {
        if self.items.len() == self.labels.len() && !self.items.is_empty() {
            self.items.clone()
        } else {
            self.labels.iter().cloned().map(TabItem::new).collect()
        }
    }
    pub(crate) fn measure_tab(&self, item: &TabItem) -> f32 {
        let sz = self.label_font_size();
        let lw = Node::measure_text(&item.label, &label_style(Color::TRANSPARENT, sz)).w;
        let iw = item.icon.map_or(0.0, |ch| {
            Node::measure_text(
                &ch.to_string(),
                &TextStyle { family: font::ICONS.into(), size: self.resolved_icon_size(), weight: Weight::Regular, color: Color::TRANSPARENT },
            ).w + space::XXS
        });
        let ctx_pad = if item.contextual { 12.0 } else { 0.0 };
        iw + lw + ctx_pad
    }
}

impl View for Tabs {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let t = ctx.theme;
        let mut r = self.rect;
        if r.size.h <= 0.0 {
            r.size.h = if self.compact { size::em(size::TITLE_BAR) } else { size::button_height() };
        }
        let chosen = self.value.get();
        let items = self.effective_items();
        let sz = self.label_font_size();
        let icon_sz = self.resolved_icon_size();
        // Rings first, so the tabs are above them for hits.
        let widths: Vec<f32> = items.iter().map(|it| self.measure_tab(it)).collect();
        let mut rings = Vec::new();
        let mut x = r.x();
        for w in &widths {
            rings.push(focus_ring(ctx, inflate(Rect::new(x, r.y(), *w, r.h()), 2.0), radius::XS));
            x += w + TAB_GAP;
        }
        let row = ctx.add(Node::Rect { rect: r, fill: Color::TRANSPARENT, radius: 0.0 });
        // The hairline under the row.
        ctx.tree.insert(Some(row), Node::Rect { rect: Rect::new(r.x(), r.y() + r.h() - stroke::DEFAULT, r.w(), stroke::DEFAULT), fill: t.border_default(), radius: 0.0 });
        let visible = ctx.is_focus_visible(row);
        let mut x = r.x();
        for (i, item) in items.iter().enumerate() {
            let on = i == chosen;
            let tab_w = widths[i];
            let tab = Rect::new(x, r.y(), tab_w, r.h());
            let ring = rings[i];
            let hit = ctx.tree.insert(Some(row), Node::Rect { rect: tab, fill: Color::TRANSPARENT, radius: 0.0 });
            let hovered = ctx.is_hovered(hit) && !on;

            if item.contextual {
                let pill_h = (r.h() - 8.0).max(18.0);
                let pill_y = r.y() + (r.h() - pill_h) / 2.0;
                let pill_fill = if hovered {
                    t.state_hover().over(t.accent_bg())
                } else {
                    t.accent_bg()
                };
                ctx.tree.insert(Some(hit), Node::Rect {
                    rect: Rect::new(x, pill_y, tab_w, pill_h),
                    fill: pill_fill,
                    radius: radius::XS,
                });
            }

            let color = if item.contextual {
                t.accent_fg()
            } else if on || hovered {
                t.text_primary()
            } else {
                t.text_secondary()
            };
            let mut tx = x + if item.contextual { 6.0 } else { 0.0 };
            if let Some(ch) = item.icon {
                let ist = TextStyle { family: font::ICONS.into(), size: icon_sz, weight: Weight::Regular, color };
                let isz = Node::measure_text(&ch.to_string(), &ist);
                ctx.tree.insert(Some(hit), Node::Text {
                    rect: Rect::new(tx, r.y() + (r.h() - isz.h) / 2.0, isz.w, isz.h),
                    content: ch.to_string(),
                    style: ist,
                });
                tx += isz.w + space::XXS;
            }
            let ls = Node::measure_text(&item.label, &label_style(color, sz));
            ctx.tree.insert(Some(hit), Node::Text {
                rect: Rect::new(tx, r.y() + (r.h() - ls.h) / 2.0, ls.w, ls.h),
                content: item.label.clone(),
                style: label_style(color, sz),
            });
            ctx.tree.insert(Some(hit), Node::Rect {
                rect: Rect::new(x, r.y() + r.h() - TAB_BAR, tab_w, TAB_BAR),
                fill: if on { t.accent_mark() } else { Color::TRANSPARENT },
                radius: TAB_BAR / 2.0,
            });
            if visible && on {
                light_ring(ctx, ring);
            }
            ctx.on_click(hit, pick(&self.value, i, &self.on_change));
            if let Some(dbl) = &self.on_double_click {
                let dbl = dbl.clone();
                ctx.on_double_click(hit, move || dbl(i));
            }
            if let Some(tip) = &item.tooltip {
                ctx.tooltip(hit, tip.clone());
            }
            x += tab_w + TAB_GAP;
        }
        group_keys(ctx, row, self.value.clone(), items.len(), self.on_change.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::event::Modifiers;
    use crate::geom::Point;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    fn dirty() -> Arc<AtomicBool> { Arc::new(AtomicBool::new(true)) }

    fn click(app: &mut App<impl View>, x: f32, y: f32) {
        app.handle_event(Event::PointerDown { at: Point::new(x, y) });
        app.handle_event(Event::PointerUp { at: Point::new(x, y) });
        app.tick();
    }

    fn key(app: &mut App<impl View>, k: Key, chars: &str) {
        app.handle_event(Event::Key { kind: KeyEventKind::Down, key: k, modifiers: Modifiers::default(), chars: chars.into() });
        app.tick();
    }

    struct One<V: View>(V);
    impl<V: View> View for One<V> {
        #[cfg_attr(debug_assertions, track_caller)]
        fn render(&self, ctx: &mut Ctx) { self.0.render(ctx) }
    }

    #[test]
    fn a_checkbox_flips_on_a_click_on_its_label_and_on_space() {
        let d = dirty();
        let v = Mutable::with_dirty(Check::Off, d.clone());
        let mut app = App::new_with_flag(One(Checkbox::new(v.clone(), "Remember me").at(10.0, 10.0)), d);
        app.tick();
        click(&mut app, 40.0, 18.0); // on the label, not the box
        assert_eq!(v.get(), Check::On);
        key(&mut app, Key::Char, " ");
        assert_eq!(v.get(), Check::Off);
        v.set(Check::Mixed);
        app.tick();
        click(&mut app, 14.0, 18.0);
        assert_eq!(v.get(), Check::On, "a click on mixed checks it");
    }

    #[test]
    fn a_disabled_checkbox_does_nothing() {
        let d = dirty();
        let v = Mutable::with_dirty(Check::Off, d.clone());
        let mut app = App::new_with_flag(One(Checkbox::new(v.clone(), "Off").at(10.0, 10.0).enabled(false)), d);
        app.tick();
        click(&mut app, 14.0, 18.0);
        assert_eq!(v.get(), Check::Off);
        assert_eq!(app.focused(), None, "and takes no focus");
    }

    #[test]
    fn a_toggle_flips_and_reports() {
        let d = dirty();
        let v = Mutable::with_dirty(false, d.clone());
        let seen = Rc::new(std::cell::Cell::new(None));
        let s = seen.clone();
        let mut app = App::new_with_flag(One(Toggle::new(v.clone(), "Wi-Fi").at(0.0, 0.0).on_change(move |b| s.set(Some(b)))), d);
        app.tick();
        click(&mut app, 10.0, 9.0);
        assert!(v.get());
        assert_eq!(seen.get(), Some(true));
    }

    #[test]
    fn radios_pick_by_click_and_arrows_wrap() {
        let d = dirty();
        let v = Mutable::with_dirty(0usize, d.clone());
        let mut app = App::new_with_flag(One(RadioGroup::new(v.clone(), ["Daily", "Weekly", "Never"]).at(0.0, 0.0)), d);
        app.tick();
        let row = em(BOX).max(Node::measure_text("Mg", &label_style(Color::TRANSPARENT, type_size::MD)).h) + RADIO_ROW_GAP;
        click(&mut app, 8.0, row * 2.0 + 8.0);
        assert_eq!(v.get(), 2);
        // The group is one Tab stop; arrows move the choice and wrap.
        key(&mut app, Key::Tab, "");
        key(&mut app, Key::Down, "");
        assert_eq!(v.get(), 0);
        key(&mut app, Key::Up, "");
        assert_eq!(v.get(), 2);
    }

    #[test]
    fn segments_and_tabs_pick_by_click_and_arrow() {
        let d = dirty();
        let v = Mutable::with_dirty(0usize, d.clone());
        let mut app = App::new_with_flag(One(Segmented::new(v.clone(), ["Day", "Week", "Month"]).at(0.0, 0.0).width(300.0)), d);
        app.tick();
        click(&mut app, 250.0, 16.0);
        assert_eq!(v.get(), 2);
        key(&mut app, Key::Tab, "");
        key(&mut app, Key::Right, "");
        assert_eq!(v.get(), 0);

        let d = dirty();
        let v = Mutable::with_dirty(0usize, d.clone());
        let mut app = App::new_with_flag(One(Tabs::new(v.clone(), ["General", "Privacy"]).at(0.0, 0.0).width(400.0)), d);
        app.tick();
        let w = Node::measure_text("General", &label_style(Color::TRANSPARENT, type_size::MD)).w;
        click(&mut app, w + TAB_GAP + 4.0, 16.0);
        assert_eq!(v.get(), 1);
    }

    #[test]
    fn a_state_change_keeps_the_node_count() {
        let d = dirty();
        let v = Mutable::with_dirty(Check::Off, d.clone());
        let mut app = App::new_with_flag(One(Checkbox::new(v.clone(), "x").at(0.0, 0.0)), d);
        let before = app.tick().len();
        v.set(Check::On);
        let deltas = app.tick();
        assert!(deltas.iter().all(|d| !matches!(d, crate::node::NodeDelta::Added { .. } | crate::node::NodeDelta::Removed { .. })), "only payloads change");
        assert!(before > 0);
    }

    #[test]
    fn segmented_multi_toggles_independently_with_accent_bg_and_tooltips() {
        let d = dirty();
        let vals = Mutable::with_dirty(vec![true, false, false, true], d.clone());
        let last = Rc::new(std::cell::Cell::new(None));

        struct MultiView(Mutable<Vec<bool>>, Rc<std::cell::Cell<Option<(usize, bool)>>>);
        impl View for MultiView {
            fn render(&self, ctx: &mut Ctx) {
                let l = self.1.clone();
                Segmented::multi_state(
                    self.0.clone(),
                    [
                        SegmentItem::icon(crate::widgets::phosphor::TEXT_B).tooltip("Bold  Ctrl+B"),
                        SegmentItem::icon(crate::widgets::phosphor::TEXT_ITALIC).tooltip("Italic  Ctrl+I"),
                        SegmentItem::icon(crate::widgets::phosphor::TEXT_UNDERLINE).tooltip("Underline  Ctrl+U"),
                        SegmentItem::icon(crate::widgets::phosphor::TEXT_STRIKETHROUGH).tooltip("Strike"),
                    ],
                )
                .compact()
                .at(10.0, 10.0)
                .width(120.0)
                .on_toggle(move |i, on| l.set(Some((i, on))))
                .render(ctx);
            }
        }

        let mut app = App::new_with_flag(MultiView(vals.clone(), last.clone()), d);
        app.tick();
        let t = app.theme;
        // Active segments in multi mode use accent_bg() + accent_fg().
        assert!(app.tree().iter().any(|(_, n)| matches!(n, Node::Rect { fill, .. } if *fill == t.accent_bg())));
        assert!(app.tree().iter().any(|(_, n)| matches!(n, Node::Text { style, .. } if style.color == t.accent_fg())));

        // Click second segment (Italic) -> turns true without turning off Bold or Strike.
        click(&mut app, 50.0, 22.0);
        assert_eq!(vals.get_cloned(), vec![true, true, false, true]);
        assert_eq!(last.get(), Some((1, true)));

        // Click first segment (Bold) -> turns false.
        click(&mut app, 22.0, 22.0);
        assert_eq!(vals.get_cloned(), vec![false, true, false, true]);
        assert_eq!(last.get(), Some((0, false)));
    }

    #[test]
    fn tabs_compact_contextual_icon_and_double_click() {
        let d = dirty();
        let tab = Mutable::with_dirty(0usize, d.clone());
        let dbl = Rc::new(std::cell::Cell::new(None));

        struct RibbonTabs(Mutable<usize>, Rc<std::cell::Cell<Option<usize>>>);
        impl View for RibbonTabs {
            fn render(&self, ctx: &mut Ctx) {
                let dl = self.1.clone();
                Tabs::items(
                    self.0.clone(),
                    [
                        TabItem::new("Home").icon(crate::widgets::phosphor::FILE_TEXT),
                        TabItem::new("Insert"),
                        TabItem::contextual("Table"),
                    ],
                )
                .compact()
                .at(10.0, 0.0)
                .width(400.0)
                .on_double_click(move |i| dl.set(Some(i)))
                .render(ctx);
            }
        }

        let mut app = App::new_with_flag(RibbonTabs(tab.clone(), dbl.clone()), d);
        app.tick();
        let t = app.theme;
        // Contextual tab renders accent_bg() pill + accent_fg() text.
        assert!(app.tree().iter().any(|(_, n)| matches!(n, Node::Rect { fill, .. } if *fill == t.accent_bg())));
        assert!(app.tree().iter().any(|(_, n)| matches!(n, Node::Text { content, style, .. } if content == "Table" && style.color == t.accent_fg())));

        // Double-click the Home tab within 350ms -> fires on_double_click(0).
        app.set_time(100.0);
        click(&mut app, 24.0, 16.0);
        app.set_time(250.0);
        click(&mut app, 24.0, 16.0);
        assert_eq!(dbl.get(), Some(0));
    }

    #[test]
    fn segmented_single_select_uses_accent_bg_distinct_from_elevated() {
        for mode in [crate::theme::Mode::Light, crate::theme::Mode::Dark] {
            let d = dirty();
            let v = Mutable::with_dirty(1usize, d.clone());
            let mut app = App::new_with_flag(
                One(Segmented::new(v, ["Small (8%)", "Default (10%)", "Large (12%)"]).at(0.0, 0.0).width(320.0)),
                d,
            );
            app.theme = crate::theme::Semantic { mode };
            app.tick();
            let t = app.theme;
            assert_ne!(t.accent_bg(), t.bg_elevated());
            assert!(app.tree().iter().any(|(_, n)| matches!(n, Node::Rect { fill, .. } if *fill == t.accent_bg())));
            assert!(app.tree().iter().any(|(_, n)| matches!(n, Node::Rect { fill, .. } if *fill == t.accent_mark())));
            assert!(app.tree().iter().any(|(_, n)| matches!(
                n,
                Node::Text { content, style, .. } if content == "Default (10%)" && style.color == t.accent_fg()
            )));
        }
    }
}
