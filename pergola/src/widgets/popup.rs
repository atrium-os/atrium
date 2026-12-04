//! Floating surfaces drawn in the window's overlay layer
//! ([`Ctx::overlay`]): `Menu`, `Dropdown` and `Dialog` (visual language
//! rev. 2 §14.2).
//!
//! A floating surface is `bg-elevated` with a 1px `border-default` edge
//! (the §5 shadow waits for a Fresco op). It takes focus when it opens and
//! gives it back when it closes; Escape closes the topmost one, and a
//! press outside a menu or on a dialog's scrim closes it too.
//!
//! A menu given an anchor ([`Menu::anchored`]; a `Dropdown`'s list always
//! is) opens as a pop-up window when the app runs in a `Window`
//! ([`crate::popup`]): frescod places it, so it reaches past the window's
//! edge, flips above when there is no room below, and takes it down on a
//! press outside (which goes no further) or a change of focus. Without a
//! `Window` (tests) it draws in the overlay layer, clipped by the window.

use std::rc::Rc;
use std::sync::Arc;

use crate::event::{Event, Key, KeyEventKind};
use crate::geom::{Axis, Rect};
use crate::layout::{Align, FlexStyle, Justify};
use crate::node::{Node, NodeId, TextStyle};
use crate::reactive::Mutable;
use crate::theme::{font, radius, size, space, stroke, type_size, Weight};
use crate::view::{Ctx, View};
use crate::widgets::button::Button;
use crate::Color;

/// Inset of a menu's items from its edge.
pub const MENU_INSET: f32 = 4.0;
/// Gap between a dropdown and the menu it opens.
pub const MENU_GAP: f32 = 4.0;
/// The gutter before labels when a menu has check or radio marks.
pub const MARK_GUTTER: f32 = 16.0;
/// The widest a menu grows to fit its items.
pub const MENU_MAX_W: f32 = 420.0;
/// The accent edge of a menu hanging from a lit (attached) menu button.
pub const ATTACHED_EDGE: f32 = 2.0;
/// A press-catcher bigger than any window: frescod clips it.
const EVERYWHERE: Rect = Rect::new(-100_000.0, -100_000.0, 200_000.0, 200_000.0);

fn inflate(r: Rect, d: f32) -> Rect {
    Rect::new(r.x() - d, r.y() - d, r.w() + 2.0 * d, r.h() + 2.0 * d)
}

fn text(color: Color, sz: f32, family: &str, weight: Weight) -> TextStyle {
    TextStyle { family: family.into(), size: sz, weight, color }
}

/// A floating surface's body: the edge, then the fill. Returns the fill.
fn surface(ctx: &mut Ctx, r: Rect, rad: f32) -> NodeId {
    let t = ctx.theme;
    let e = ctx.add(Node::Rect { rect: r, fill: t.border_default(), radius: rad });
    ctx.tree.insert(Some(e), Node::Rect { rect: inflate(r, -stroke::DEFAULT), fill: t.bg_elevated(), radius: rad - stroke::DEFAULT })
}

// ── Menu ────────────────────────────────────────────────────────────────

/// A mark before an item's label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mark {
    #[default]
    None,
    /// A check box item: a check when on.
    Check(bool),
    /// One of a group: a dot on the chosen one.
    Radio(bool),
}

#[derive(Debug, Clone, PartialEq)]
pub struct MenuItem {
    pub label: String,
    pub shortcut: Option<String>,
    pub enabled: bool,
    /// A separator above this item.
    pub separated: bool,
    pub mark: Mark,
    /// A slider row at this value (0 to 1): the label, then a slider.
    /// It reports through [`Menu::on_slide`] and does not close the menu.
    pub slider: Option<f64>,
}

impl MenuItem {
    pub fn new(label: impl Into<String>) -> Self {
        Self { label: label.into(), shortcut: None, enabled: true, separated: false, mark: Mark::None, slider: None }
    }
    /// A slider row (a status item's volume, a brightness).
    pub fn slider(label: impl Into<String>, value: f64) -> Self {
        Self { slider: Some(value.clamp(0.0, 1.0)), ..Self::new(label) }
    }
    /// A check box item.
    pub fn checked(mut self, on: bool) -> Self {
        self.mark = Mark::Check(on);
        self
    }
    /// One of a radio group.
    pub fn radio(mut self, on: bool) -> Self {
        self.mark = Mark::Radio(on);
        self
    }
    pub fn shortcut(mut self, s: impl Into<String>) -> Self {
        self.shortcut = Some(s.into());
        self
    }
    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }
    pub fn separated(mut self) -> Self {
        self.separated = true;
        self
    }
}

/// Whether a menu is open and which item the arrows are on. The app keeps
/// it in a `Mutable` so it survives renders.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MenuState {
    pub open: bool,
    pub highlight: Option<usize>,
    /// The first item shown, when frescod gave the menu less height than
    /// all its items need and it scrolls ([`Ctx::popup_room`]).
    pub first: usize,
    /// The item the pointer was last over: moving onto another moves the
    /// highlight there, so the keys and the pointer share one highlight.
    pub hover: Option<usize>,
}

impl MenuState {
    /// Open with `highlight` on an item (keyboard opening: the first or the
    /// current one), or none (pointer opening).
    pub fn opened(highlight: Option<usize>) -> Self { Self { open: true, highlight, first: 0, hover: None } }
}

pub struct Menu {
    pub state: Mutable<MenuState>,
    pub items: Vec<MenuItem>,
    /// Top left of the menu, window px.
    pub x: f32,
    pub y: f32,
    pub width: f32,
    /// What it hangs from, for a pop-up window: the rect (window px), the
    /// side it opens on and how it lines up.
    pub anchor: Option<(Rect, crate::popup::Side, crate::popup::Align)>,
    /// Hangs from a lit menu button: an accent edge (see [`trigger`]).
    pub attached: bool,
    /// That edge's colour, when the button is lit in another (its tint).
    pub tint: Option<Color>,
    /// The most height it may take (the window's room below it): past it the
    /// items scroll, as in a pop-up frescod shrank.
    pub max_height: Option<f32>,
    on_pick: Rc<dyn Fn(usize)>,
    on_slide: Option<Rc<dyn Fn(usize, f64)>>,
}

impl Menu {
    pub fn new(state: Mutable<MenuState>, items: Vec<MenuItem>, on_pick: impl Fn(usize) + 'static) -> Self {
        Self { state, items, x: 0.0, y: 0.0, width: 220.0, anchor: None, attached: false, tint: None, max_height: None, on_pick: Rc::new(on_pick), on_slide: None }
    }
    /// At most `h` tall; the items scroll past it.
    pub fn max_height(mut self, h: f32) -> Self {
        self.max_height = Some(h.max(size::menu_item() + 2.0 * MENU_INSET));
        self
    }
    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.x = x;
        self.y = y;
        self
    }
    pub fn width(mut self, w: f32) -> Self {
        self.width = w;
        self
    }
    /// A slider item moved: its index and value (0 to 1).
    pub fn on_slide(mut self, f: impl Fn(usize, f64) + 'static) -> Self {
        self.on_slide = Some(Rc::new(f));
        self
    }
    /// Open as a pop-up window hanging from `rect` when the app's window
    /// allows (else it draws at `at` inside the window, as before).
    pub fn anchored(mut self, rect: Rect, side: crate::popup::Side, align: crate::popup::Align) -> Self {
        self.anchor = Some((rect, side, align));
        self
    }

    /// As wide as its widest item needs (label, mark gutter, shortcut),
    /// at most `MENU_MAX_W`: an icon button's menu is not cut to the
    /// button (the bar's controller menu: "Pad · held by app — Take back").
    pub fn natural_width(&self) -> f32 {
        let gutter = if self.items.iter().any(|i| i.mark != Mark::None) { MARK_GUTTER } else { 0.0 };
        let widest = self
            .items
            .iter()
            .map(|i| {
                let l = Node::measure_text(&i.label, &text(Color::TRANSPARENT, type_size::MD, font::SANS, Weight::Regular)).w;
                let k = i.shortcut.as_ref().map_or(0.0, |k| {
                    space::LG + Node::measure_text(k, &text(Color::TRANSPARENT, type_size::SM, font::MONO, Weight::Regular)).w
                });
                l + k
            })
            .fold(0.0, f32::max);
        // Paddings and the widest a menu may be are em-based: at a large
        // text size a menu grows rather than cutting its labels.
        (2.0 * MENU_INSET + 2.0 * size::em(space::SM) + gutter + widest).ceil().min(size::em(MENU_MAX_W))
    }

    /// The menu's height for its items.
    pub fn height(&self) -> f32 {
        let seps = self.items.iter().filter(|i| i.separated).count() as f32;
        MENU_INSET * 2.0 + self.items.len() as f32 * size::menu_item() + seps * (stroke::DEFAULT + 2.0 * MENU_INSET)
    }

    /// The next enabled item from `from` in direction `step`, wrapping.
    fn step(items: &[MenuItem], from: Option<usize>, step: isize) -> Option<usize> {
        let n = items.len() as isize;
        if n == 0 || !items.iter().any(|i| i.enabled) {
            return None;
        }
        let mut i = from.map_or(if step > 0 { -1 } else { n }, |f| f as isize);
        loop {
            i = (i + step).rem_euclid(n);
            if items[i as usize].enabled {
                return Some(i as usize);
            }
        }
    }
}

impl View for Menu {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let st = self.state.get();
        if !st.open {
            return;
        }
        let r = Rect::new(self.x, self.y, self.width, self.height());
        if let Some((anchor, side, align)) = self.anchor.filter(|_| ctx.popups_enabled()) {
            // Its own window: frescod places it and takes it down on a
            // press outside (which goes no further) or a change of focus.
            let spec = crate::popup::Spec { anchor, side, align, grab: true };
            let s = self.state.clone();
            ctx.popup(r, spec, move || s.set(MenuState::default()), |ctx| {
                // Shrunk to fit the screen: the items scroll in what it got.
                let room = match (ctx.popup_room(), self.max_height) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                }
                .filter(|h| *h < r.h());
                self.body(ctx, st, r, room)
            });
            return;
        }
        // A press anywhere outside closes it, and goes no further.
        let catcher = ctx.add(Node::Rect { rect: EVERYWHERE, fill: Color::TRANSPARENT, radius: 0.0 });
        let s = self.state.clone();
        ctx.on_click(catcher, move || s.set(MenuState::default()));
        let room = self.max_height.filter(|h| *h < r.h());
        self.body(ctx, st, r, room);
    }
}

impl Menu {
    /// Each item's top, from the menu's top (separators included), and
    /// the height they all take.
    fn tops(&self) -> (Vec<f32>, f32) {
        let mut y = MENU_INSET;
        let mut tops = Vec::with_capacity(self.items.len());
        for item in &self.items {
            if item.separated {
                y += stroke::DEFAULT + 2.0 * MENU_INSET;
            }
            tops.push(y);
            y += size::menu_item();
        }
        (tops, y + MENU_INSET)
    }

    /// How many items from `first` show whole in `room` (at least one).
    fn fitting(tops: &[f32], first: usize, room: f32) -> usize {
        let Some(&top) = tops.get(first) else { return 1 };
        tops[first..].iter().take_while(|&&y| y - top + MENU_INSET + size::menu_item() <= room - MENU_INSET).count().max(1)
    }

    /// The menu's surface and items in `r`; with `room`, only that much of
    /// it shows (frescod shrank it), and the items scroll from `st.first`.
    fn body(&self, ctx: &mut Ctx, st: MenuState, r: Rect, room: Option<f32>) {
        let t = ctx.theme;
        let (tops, _) = self.tops();
        let n = self.items.len();
        let (first, shown) = match room {
            Some(h) => {
                // The last items whole at the bottom at most.
                let mut last_first = n.saturating_sub(1);
                while last_first > 0 && Self::fitting(&tops, last_first - 1, h) + last_first - 1 >= n {
                    last_first -= 1;
                }
                let first = st.first.min(last_first);
                (first, Self::fitting(&tops, first, h))
            }
            None => (0, n),
        };
        // Scrolled: the first item shown sits where the first would.
        let shift = if room.is_some() { tops.get(first).map_or(0.0, |y| y - MENU_INSET) } else { 0.0 };
        let r = match room {
            Some(h) => Rect::new(r.x(), r.y(), r.w(), h),
            None => r,
        };
        let body = if self.attached {
            // Joined to the lit button: its accent as a 2px edge.
            let e = ctx.add(Node::Rect { rect: r, fill: self.tint.unwrap_or_else(|| t.accent_fill()), radius: radius::MD });
            ctx.tree.insert(Some(e), Node::Rect { rect: inflate(r, -ATTACHED_EDGE), fill: t.bg_elevated(), radius: radius::MD - ATTACHED_EDGE })
        } else {
            surface(ctx, r, radius::MD)
        };
        ctx.autofocus(body);
        // Marks get a gutter; then every label starts after it.
        let gutter = if self.items.iter().any(|i| i.mark != Mark::None) { MARK_GUTTER } else { 0.0 };
        let mut y = r.y() + MENU_INSET - shift;
        let mut hits: Vec<(NodeId, usize)> = Vec::with_capacity(shown);
        let mut hovered = None;
        for (i, item) in self.items.iter().enumerate() {
            if i < first || i >= first + shown {
                // Scrolled out of what frescod gave it.
                if item.separated {
                    y += stroke::DEFAULT + 2.0 * MENU_INSET;
                }
                y += size::menu_item();
                continue;
            }
            if item.separated {
                y += MENU_INSET;
                // Not above the first item a scrolled list shows.
                if !(room.is_some() && i == first) {
                    ctx.tree.insert(Some(body), Node::Rect { rect: Rect::new(r.x() + MENU_INSET, y, r.w() - 2.0 * MENU_INSET, stroke::DEFAULT), fill: t.border_default(), radius: 0.0 });
                }
                y += stroke::DEFAULT + MENU_INSET;
            }
            let row = Rect::new(r.x() + MENU_INSET, y, r.w() - 2.0 * MENU_INSET, size::menu_item());
            let hit = ctx.tree.insert(Some(body), Node::Rect { rect: row, fill: Color::TRANSPARENT, radius: radius::XS });
            if item.enabled && ctx.is_hovered(hit) {
                hovered = Some(i);
            }
            hits.push((hit, i));
            let color = if item.enabled { t.text_primary() } else { t.text_disabled() };
            let ls = Node::measure_text(&item.label, &text(color, type_size::MD, font::SANS, Weight::Regular));
            let lx = row.x() + space::SM + gutter;
            ctx.tree.insert(Some(hit), Node::Text {
                rect: Rect::new(lx, row.y() + (row.h() - ls.h) / 2.0, ls.w, ls.h),
                content: item.label.clone(),
                style: text(color, type_size::MD, font::SANS, Weight::Regular),
            });
            let (mx, my) = (row.x() + space::SM + 6.0, row.y() + row.h() / 2.0);
            match item.mark {
                Mark::Check(true) => {
                    ctx.tree.insert(Some(hit), Node::Path { p0: (mx - 4.0, my), p1: (mx - 1.0, my + 3.0), width: 1.5, color });
                    ctx.tree.insert(Some(hit), Node::Path { p0: (mx - 1.0, my + 3.0), p1: (mx + 5.0, my - 4.0), width: 1.5, color });
                }
                Mark::Radio(true) => {
                    ctx.tree.insert(Some(hit), Node::Rect { rect: Rect::new(mx - 3.0, my - 3.0, 6.0, 6.0), fill: color, radius: 3.0 });
                }
                _ => {}
            }
            if let Some(v) = item.slider {
                // The rest of the row, after the label.
                let sx = lx + ls.w + space::SM;
                let sw = (row.x() + row.w() - space::SM - sx).max(40.0);
                let val = Mutable::new(v);
                let mut sl = crate::widgets::Slider::new(val, 0.0, 1.0).width(sw);
                let sh = sl.rect.h();
                sl = sl.at(sx, row.y() + (row.h() - sh) / 2.0);
                if let Some(f) = self.on_slide.clone() {
                    sl = sl.on_change(move |v| f(i, v));
                }
                if !item.enabled {
                    sl = sl.enabled(false);
                }
                sl.render(ctx);
                y += size::menu_item();
                continue;
            }
            if let Some(k) = &item.shortcut {
                let kc = if item.enabled { t.text_tertiary() } else { t.text_disabled() };
                let ks = Node::measure_text(k, &text(kc, type_size::SM, font::MONO, Weight::Regular));
                ctx.tree.insert(Some(hit), Node::Text {
                    rect: Rect::new(row.x() + row.w() - space::SM - ks.w, row.y() + (row.h() - ks.h) / 2.0, ks.w, ks.h),
                    content: k.clone(),
                    style: text(kc, type_size::SM, font::MONO, Weight::Regular),
                });
            }
            if item.enabled {
                let (s, pick) = (self.state.clone(), self.on_pick.clone());
                ctx.on_click(hit, move || {
                    s.set(MenuState::default());
                    pick(i);
                });
            }
            y += size::menu_item();
        }
        // One highlight: the pointer's when it has just moved onto an item,
        // else the keys'.
        let lit = match hovered {
            Some(h) if Some(h) != st.hover => Some(h),
            _ => st.highlight,
        };
        if hovered != st.hover {
            // Remembered for the keys; the next frame draws the same.
            self.state.set(MenuState { hover: hovered, highlight: lit, ..st });
        }
        for (hit, i) in hits {
            if lit == Some(i) && self.items[i].enabled {
                if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(hit) {
                    *fill = t.selection_bg();
                }
            }
        }
        // Presses on the body between items close nothing.
        ctx.on_click(body, || {});
        let scrolls = shown < n;
        if scrolls {
            // The wheel moves the list an item a notch.
            let s = self.state.clone();
            let last = n - shown;
            ctx.on_scroll(body, move |input| {
                let crate::interaction::ScrollKind::Wheel { dy, .. } = input.kind else { return };
                if dy.abs() < 4.0 {
                    return;
                }
                let mut st = s.get();
                let from = st.first.min(last);
                st.first = if dy > 0.0 { (from + 1).min(last) } else { from.saturating_sub(1) };
                if st.first != from || st.first != s.get().first {
                    s.set(st);
                }
            });
        }
        let (s, pick, items, slide) = (self.state.clone(), self.on_pick.clone(), self.items.clone(), self.on_slide.clone());
        ctx.on_key(body, move |ev| {
            let Event::Key { kind, key, chars, .. } = ev else { return };
            if !kind.pressed() {
                return;
            }
            // Held arrows walk the menu; a held Enter or Space picks once.
            if *kind == KeyEventKind::Repeat && !matches!(key, Key::Down | Key::Up) {
                return;
            }
            let mut st = s.get();
            // Left and Right move a highlighted slider a twentieth.
            if let (Key::Left | Key::Right, Some(i)) = (key, st.highlight) {
                if let (Some(v), Some(f)) = (items[i].slider.filter(|_| items[i].enabled), &slide) {
                    let d = if *key == Key::Left { -0.05 } else { 0.05 };
                    f(i, (v + d).clamp(0.0, 1.0));
                }
                return;
            }
            match key {
                Key::Down | Key::Up => {
                    st.highlight = Menu::step(&items, st.highlight, if *key == Key::Down { 1 } else { -1 });
                    // Scrolled: keep the highlight in view.
                    if let (Some(h), true) = (st.highlight, scrolls) {
                        st.first = if h < first {
                            h
                        } else if h >= first + shown {
                            h + 1 - shown
                        } else {
                            first
                        };
                        // At the first or last item that can be chosen, show
                        // the ones beyond it too (a heading, a greyed item).
                        let enabled: Vec<usize> = items.iter().enumerate().filter(|(_, i)| i.enabled).map(|(k, _)| k).collect();
                        if enabled.first() == Some(&h) && h < shown {
                            st.first = 0;
                        } else if enabled.last() == Some(&h) && items.len() - h <= shown {
                            st.first = items.len() - shown;
                        }
                    }
                }
                Key::Escape => st = MenuState::default(),
                Key::Enter => {
                    if let Some(i) = st.highlight.filter(|&i| items[i].enabled && items[i].slider.is_none()) {
                        s.set(MenuState::default());
                        pick(i);
                    }
                    return;
                }
                Key::Char if chars == " " => {
                    if let Some(i) = st.highlight.filter(|&i| items[i].enabled && items[i].slider.is_none()) {
                        s.set(MenuState::default());
                        pick(i);
                    }
                    return;
                }
                _ => return,
            }
            s.set(st);
        });
    }
}

// ── Dropdown ────────────────────────────────────────────────────────────

/// A select: the secondary button's body with the chosen label and a
/// caret; it opens a menu of the options under itself.
pub struct Dropdown {
    pub value: Mutable<usize>,
    pub options: Vec<String>,
    pub menu: Mutable<MenuState>,
    pub rect: Rect,
    /// The trusted-surface look (see [`trigger`]).
    pub attached: bool,
    on_change: Option<Rc<dyn Fn(usize)>>,
}

impl Dropdown {
    pub fn new(value: Mutable<usize>, menu: Mutable<MenuState>, options: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            value,
            options: options.into_iter().map(Into::into).collect(),
            menu,
            rect: Rect::new(0.0, 0.0, 180.0, size::button_height()),
            attached: false,
            on_change: None,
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
    /// The trusted-surface look: lit while open, the list joined to it.
    pub fn attached(mut self) -> Self {
        self.attached = true;
        self
    }
    pub fn on_change(mut self, f: impl Fn(usize) + 'static) -> Self {
        self.on_change = Some(Rc::new(f));
        self
    }
}

impl View for Dropdown {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let r = self.rect;
        let cur = self.value.get().min(self.options.len().saturating_sub(1));
        let label = self.options.get(cur).cloned().unwrap_or_default();
        trigger(ctx, r, &label, &self.menu, Some(cur), self.attached);
        if self.menu.get().open {
            let items: Vec<MenuItem> = self.options.iter().map(MenuItem::new).collect();
            let (value, cb) = (self.value.clone(), self.on_change.clone());
            let m = Menu::new(self.menu.clone(), items, move |i| {
                value.set(i);
                if let Some(f) = &cb {
                    f(i);
                }
            });
            open_menu_anchored(ctx, m, r, self.attached, crate::popup::Side::Below, crate::popup::Align::Start, None);
        }
    }
}

/// Compute top-left `(x, y)` for a headless overlay anchored to `r` on `side`
/// with alignment `align` and gap `gap`.
pub(crate) fn anchored_pos(
    r: Rect,
    w: f32,
    h: f32,
    gap: f32,
    side: crate::popup::Side,
    align: crate::popup::Align,
) -> (f32, f32) {
    let aligned_x = match align {
        crate::popup::Align::Start => r.x(),
        crate::popup::Align::Center => r.x() + (r.w() - w) / 2.0,
        crate::popup::Align::End => r.x() + r.w() - w,
    };
    let aligned_y = match align {
        crate::popup::Align::Start => r.y(),
        crate::popup::Align::Center => r.y() + (r.h() - h) / 2.0,
        crate::popup::Align::End => r.y() + r.h() - h,
    };
    match side {
        crate::popup::Side::Below => (aligned_x, r.y() + r.h() + gap),
        crate::popup::Side::Above => (aligned_x, r.y() - gap - h),
        crate::popup::Side::Right => (r.x() + r.w() + gap, aligned_y),
        crate::popup::Side::Left => (r.x() - gap - w, aligned_y),
    }
}

/// The menu anchored to a trigger at `r`: a pop-up hanging from it when the
/// window allows, at least as wide. Attached: no gap, joined to it.
pub(crate) fn open_menu_anchored(
    ctx: &mut Ctx,
    m: Menu,
    r: Rect,
    attached: bool,
    side: crate::popup::Side,
    align: crate::popup::Align,
    tint: Option<Color>,
) {
    let gap = if attached { 0.0 } else { MENU_GAP };
    let w = r.w().max(160.0).max(m.natural_width());
    let h = m.max_height.map_or(m.height(), |mh| mh.min(m.height()));
    let (x, y) = anchored_pos(r, w, h, gap, side, align);
    let mut m = m
        .at(x, y)
        .width(w)
        // The gap is part of the anchor, so a flipped list keeps it.
        .anchored(Rect::new(r.x(), r.y() - gap, r.w(), r.h() + 2.0 * gap), side, align);
    m.attached = attached;
    m.tint = tint;
    ctx.overlay(move |ctx| m.render(ctx));
}

/// A panel anchored to a trigger at `r`, opening as a pop-up window when
/// enabled or a headless overlay placed via [`anchored_pos`] otherwise.
#[allow(clippy::too_many_arguments)]
pub(crate) fn open_panel_anchored(
    ctx: &mut Ctx,
    r: Rect,
    size: crate::geom::Size,
    attached: bool,
    side: crate::popup::Side,
    align: crate::popup::Align,
    tint: Option<Color>,
    open: Mutable<MenuState>,
    content: PanelContent,
) {
    let gap = if attached { 0.0 } else { MENU_GAP };
    let (w, h) = (size.w.max(r.w()), size.h);
    let (x, y) = anchored_pos(r, w, h, gap, side, align);
    let pr = Rect::new(x, y, w, h);
    let anchor = Rect::new(r.x(), r.y() - gap, r.w(), r.h() + 2.0 * gap);
    ctx.overlay(move |ctx| {
        let close = {
            let o = open.clone();
            move || o.set(MenuState::default())
        };
        if ctx.popups_enabled() {
            let spec = crate::popup::Spec { anchor, side, align, grab: true };
            ctx.popup(pr, spec, close, |ctx| panel_body(ctx, pr, attached, tint, &open, &content));
        } else {
            let catcher = ctx.add(Node::Rect { rect: EVERYWHERE, fill: Color::TRANSPARENT, radius: 0.0 });
            ctx.on_click(catcher, close);
            panel_body(ctx, pr, attached, tint, &open, &content);
        }
    });
}

#[derive(Clone, Copy, Default)]
struct TriggerOpts<'a> {
    lead: Option<char>,
    active: bool,
    enabled: bool,
    tooltip: Option<&'a str>,
}

/// Minimum width for a labeled trigger (`pad + lead + label + gap + caret + pad`)
/// so the trailing chevron never collides with the label's last character.
fn labeled_trigger_min_width(label: &str, lead: Option<char>, h: f32) -> f32 {
    let compact = h > 0.0 && h <= size::button_height_compact() + 1.0;
    let pad = if compact { space::XS } else { space::SM };
    let label_sz = if compact { type_size::SM } else { type_size::MD };
    let lead_sz = if compact { 14.0 } else { 16.0 };
    let ls = Node::measure_text(label, &text(Color::TRANSPARENT, label_sz, font::SANS, Weight::Medium));
    let lead_w = lead.map_or(0.0, |ch| {
        Node::measure_text(&ch.to_string(), &text(Color::TRANSPARENT, lead_sz, font::ICONS, Weight::Regular)).w
            + space::XXS
    });
    let caret_gap = if compact { 6.0 } else { space::XS };
    let caret_w = 8.0;
    (pad + lead_w + ls.w + caret_gap + caret_w + pad).ceil()
}

/// A button that opens a menu: a secondary button's body with `label` and
/// a caret. `cur`: the item the keyboard opens on (a select's value).
///
/// `attached` is the trusted-surface look (the Forum bar, visual language
/// §14.2 "Menu button, attached"): while open the button is filled with
/// the accent, its label and caret on it, the caret turned up, and the
/// menu hangs from it with no gap inside an accent edge. An app cannot
/// draw in the bar, so a fake menu under it has no lit button above it.
fn trigger(ctx: &mut Ctx, r: Rect, label: &str, menu: &Mutable<MenuState>, cur: Option<usize>, attached: bool) -> NodeId {
    trigger_with(ctx, r, label, None, menu, cur, attached, TriggerOpts { enabled: true, ..Default::default() })
}

/// An icon trigger's glyph: Phosphor char, size, colour (default
/// `text-secondary`).
#[derive(Clone)]
pub struct TriggerIcon {
    pub glyph: char,
    pub size: f32,
    pub color: Option<Color>,
    /// A vector icon (Lucide-style strokes, viewBox 0..24) drawn instead
    /// of the glyph: a status item's icon from the app's bundle.
    pub vector: Option<std::sync::Arc<crate::icon::IconGeometry>>,
    /// The lit (open) fill in place of the accent: a status item lit in
    /// its app's colour. Its caller makes sure `text_on_accent` reads on it.
    pub tint: Option<Color>,
}

fn trigger_with(
    ctx: &mut Ctx,
    r: Rect,
    label: &str,
    icon: Option<TriggerIcon>,
    menu: &Mutable<MenuState>,
    cur: Option<usize>,
    attached: bool,
    opts: TriggerOpts<'_>,
) -> NodeId {
    let t = ctx.theme;
    let open = opts.enabled && menu.get().open;
    let lit = attached && open;
    if let Some(ic) = icon {
        return icon_trigger(ctx, r, ic, menu, lit, opts);
    }
    let compact = r.h() > 0.0 && r.h() <= size::button_height_compact() + 1.0;
    let pad = if compact { space::XS } else { space::SM };
    let label_sz = if compact { type_size::SM } else { type_size::MD };
    let lead_sz = if compact { 14.0 } else { 16.0 };

    let halo = ctx.add(Node::Rect { rect: inflate(r, 3.0), fill: Color::TRANSPARENT, radius: radius::SM + 3.0 });
    let ring = ctx.add(Node::Rect { rect: inflate(r, 1.0), fill: Color::TRANSPARENT, radius: radius::SM + 1.0 });
    let edge_color = if !opts.enabled {
        t.border_default()
    } else if lit {
        t.accent_fill()
    } else if opts.active {
        t.accent_mark()
    } else {
        t.border_strong()
    };
    let edge = ctx.add(Node::Rect { rect: r, fill: edge_color, radius: radius::SM });
    let hovered = opts.enabled && ctx.is_hovered(edge);
    let pressed = opts.enabled && ctx.is_pressed(edge);
    let body = if !opts.enabled {
        t.bg_surface()
    } else if lit {
        if hovered || pressed { t.accent_fill_hover() } else { t.accent_fill() }
    } else if opts.active {
        let base = t.accent_bg();
        if pressed || open {
            t.state_pressed().over(base)
        } else if hovered {
            t.state_hover().over(base)
        } else {
            base
        }
    } else {
        let base = t.bg_elevated();
        if pressed || open {
            t.state_pressed().over(base)
        } else if hovered {
            t.state_hover().over(base)
        } else {
            base
        }
    };
    ctx.tree.insert(Some(edge), Node::Rect { rect: inflate(r, -stroke::DEFAULT), fill: body, radius: radius::SM - stroke::DEFAULT });
    let fg = if !opts.enabled {
        t.text_disabled()
    } else if lit {
        t.text_on_accent()
    } else if opts.active {
        t.accent_fg()
    } else {
        t.text_primary()
    };
    let mut lx = r.x() + pad;
    if let Some(ch) = opts.lead {
        let icon_style = text(fg, lead_sz, font::ICONS, Weight::Regular);
        let gs = Node::measure_text(&ch.to_string(), &icon_style);
        ctx.tree.insert(Some(edge), Node::Text {
            rect: Rect::new(lx, r.y() + (r.h() - gs.h) / 2.0, gs.w, gs.h),
            content: ch.to_string(),
            style: icon_style,
        });
        lx += gs.w + space::XXS;
    }
    let ls = Node::measure_text(label, &text(fg, label_sz, font::SANS, Weight::Medium));
    ctx.tree.insert(Some(edge), Node::Text {
        rect: Rect::new(lx, r.y() + (r.h() - ls.h) / 2.0, ls.w, ls.h),
        content: label.to_string(),
        style: text(fg, label_sz, font::SANS, Weight::Medium),
    });
    // The caret: a chevron of two strokes; up while lit.
    let (cx, cy) = (r.x() + r.w() - pad - 4.0, r.y() + r.h() / 2.0);
    let caret_color = if !opts.enabled {
        t.text_disabled()
    } else if lit {
        t.text_on_accent()
    } else if opts.active {
        t.accent_fg()
    } else {
        t.text_secondary()
    };
    let d = if lit { -2.0 } else { 2.0 };
    ctx.tree.insert(Some(edge), Node::Path { p0: (cx - 4.0, cy - d), p1: (cx, cy + d), width: 1.5, color: caret_color });
    ctx.tree.insert(Some(edge), Node::Path { p0: (cx, cy + d), p1: (cx + 4.0, cy - d), width: 1.5, color: caret_color });
    if opts.enabled && ctx.is_focus_visible(edge) {
        for (id, col) in [(halo, t.accent_bg()), (ring, t.focus_ring())] {
            if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(id) {
                *fill = col;
            }
        }
    }
    if opts.enabled {
        let m = menu.clone();
        ctx.on_click(edge, move || {
            let open = m.get().open;
            m.set(if open { MenuState::default() } else { MenuState::opened(None) });
        });
        let m = menu.clone();
        ctx.on_key(edge, move |ev| {
            if let Event::Key { kind: KeyEventKind::Down, key, chars, .. } = ev {
                if matches!(key, Key::Down | Key::Up | Key::Enter) || (*key == Key::Char && chars == " ") {
                    m.set(MenuState::opened(Some(cur.unwrap_or(0))));
                }
            }
        });
        ctx.focusable(edge);
    }
    if let Some(tip) = opts.tooltip {
        ctx.tooltip(edge, tip);
    }
    edge
}

/// An icon trigger (a ghost button: no edge, a hover fill; the bar's
/// icons): lit, it is filled with the accent and the glyph is
/// `text-on-accent`.
fn icon_trigger(
    ctx: &mut Ctx,
    r: Rect,
    ic: TriggerIcon,
    menu: &Mutable<MenuState>,
    lit: bool,
    opts: TriggerOpts<'_>,
) -> NodeId {
    let t = ctx.theme;
    let halo = ctx.add(Node::Rect { rect: inflate(r, 3.0), fill: Color::TRANSPARENT, radius: radius::SM + 3.0 });
    let ring = ctx.add(Node::Rect { rect: inflate(r, 1.0), fill: Color::TRANSPARENT, radius: radius::SM + 1.0 });
    let edge = ctx.add(Node::Rect { rect: r, fill: Color::TRANSPARENT, radius: radius::SM });
    let hovered = opts.enabled && ctx.is_hovered(edge);
    let pressed = opts.enabled && ctx.is_pressed(edge);
    let open = opts.enabled && menu.get().open;
    let fill = if !opts.enabled {
        Color::TRANSPARENT
    } else if lit {
        let hot = hovered || pressed;
        match ic.tint {
            Some(c) if hot => Color::rgba(c.r * 0.85, c.g * 0.85, c.b * 0.85, 1.0),
            Some(c) => c,
            None if hot => t.accent_fill_hover(),
            None => t.accent_fill(),
        }
    } else if opts.active {
        let base = t.accent_bg();
        if pressed || open {
            t.state_pressed().over(base)
        } else if hovered {
            t.state_hover().over(base)
        } else {
            base
        }
    } else if pressed || open {
        t.state_pressed()
    } else if hovered {
        t.state_hover()
    } else {
        Color::TRANSPARENT
    };
    if let Some(Node::Rect { fill: f, .. }) = ctx.tree.get_mut(edge) {
        *f = fill;
    }
    let color = if !opts.enabled {
        t.text_disabled()
    } else if lit {
        t.text_on_accent()
    } else if opts.active {
        t.accent_fg()
    } else {
        ic.color.unwrap_or_else(|| t.text_secondary())
    };
    if let Some(v) = &ic.vector {
        // Strokes as Lucide draws them (2 in 24), centred in the button.
        // `size` is points, like a glyph's: a glyph grows with the text
        // size where it is drawn, so a vector icon grows here.
        let sz = crate::theme::size::em(ic.size);
        let (x, y) = (r.x() + (r.w() - sz) / 2.0, r.y() + (r.h() - sz) / 2.0);
        crate::icon::draw_icon(ctx, v, x, y, sz, (sz / 12.0).max(1.0), color);
    } else {
        let gs = Node::measure_text(&ic.glyph.to_string(), &text(color, ic.size, font::ICONS, Weight::Regular));
        ctx.tree.insert(Some(edge), Node::Text {
            rect: Rect::new(r.x() + (r.w() - gs.w) / 2.0, r.y() + (r.h() - gs.h) / 2.0, gs.w, gs.h),
            content: ic.glyph.to_string(),
            style: text(color, ic.size, font::ICONS, Weight::Regular),
        });
    }
    if opts.enabled && ctx.is_focus_visible(edge) {
        for (id, col) in [(halo, t.accent_bg()), (ring, t.focus_ring())] {
            if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(id) {
                *fill = col;
            }
        }
    }
    if opts.enabled {
        let m = menu.clone();
        ctx.on_click(edge, move || {
            let open = m.get().open;
            m.set(if open { MenuState::default() } else { MenuState::opened(None) });
        });
        let m = menu.clone();
        ctx.on_key(edge, move |ev| {
            if let Event::Key { kind: KeyEventKind::Down, key, chars, .. } = ev {
                if matches!(key, Key::Down | Key::Up | Key::Enter) || (*key == Key::Char && chars == " ") {
                    m.set(MenuState::opened(Some(0)));
                }
            }
        });
        ctx.focusable(edge);
    }
    if let Some(tip) = opts.tooltip {
        ctx.tooltip(edge, tip);
    }
    edge
}

// ── MenuButton ──────────────────────────────────────────────────────────

/// A button that opens a menu of actions (the Forum bar's controller
/// menu): the label stays, an item runs `on_pick`. `attached()` gives the
/// trusted-surface look (see [`trigger`]).
pub struct MenuButton {
    pub label: String,
    pub items: Vec<MenuItem>,
    pub menu: Mutable<MenuState>,
    pub rect: Rect,
    pub attached: bool,
    /// An icon instead of the label and caret (the label stays its
    /// accessible name).
    pub icon: Option<TriggerIcon>,
    /// Passed to its [`Menu::max_height`].
    pub max_height: Option<f32>,
    pub tooltip: Option<String>,
    pub align: Option<crate::popup::Align>,
    pub side: crate::popup::Side,
    pub lead: Option<char>,
    pub active: bool,
    pub enabled: bool,
    on_pick: Rc<dyn Fn(usize)>,
    on_slide: Option<Rc<dyn Fn(usize, f64)>>,
}

impl MenuButton {
    /// Its menu at most `h` tall; the items scroll past it.
    pub fn max_height(mut self, h: f32) -> Self {
        self.max_height = Some(h);
        self
    }
    pub fn new(label: impl Into<String>, menu: Mutable<MenuState>, items: Vec<MenuItem>, on_pick: impl Fn(usize) + 'static) -> Self {
        Self {
            label: label.into(),
            items,
            menu,
            rect: Rect::new(0.0, 0.0, 160.0, size::button_height()),
            attached: false,
            icon: None,
            max_height: None,
            tooltip: None,
            align: None,
            side: crate::popup::Side::Below,
            lead: None,
            active: false,
            enabled: true,
            on_pick: Rc::new(on_pick),
            on_slide: None,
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
    /// Compact trigger height (`size::button_height_compact()`, `24 pt` at 100%).
    pub fn compact(mut self) -> Self {
        self.rect.size.h = size::button_height_compact();
        self
    }
    /// Tooltip shown after hovering the trigger.
    pub fn tooltip(mut self, t: impl Into<String>) -> Self {
        self.tooltip = Some(t.into());
        self
    }
    /// Horizontal alignment of the popup relative to the trigger.
    pub fn align(mut self, align: crate::popup::Align) -> Self {
        self.align = Some(align);
        self
    }
    /// Which side of the trigger the popup opens on (`Below` by default).
    pub fn side(mut self, side: crate::popup::Side) -> Self {
        self.side = side;
        self
    }
    /// Leading Phosphor glyph drawn before the label.
    pub fn lead(mut self, ch: char) -> Self {
        self.lead = Some(ch);
        self
    }
    /// Toggled-on appearance (`accent_bg()` + `accent_fg()`).
    pub fn active(mut self, on: bool) -> Self {
        self.active = on;
        self
    }
    /// Enable or disable opening the menu.
    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }
    /// Width that fits the trigger's label, optional leading icon, and caret
    /// without colliding.
    pub fn natural_width(&self) -> f32 {
        if self.icon.is_some() {
            return self.rect.w();
        }
        let min_w = labeled_trigger_min_width(&self.label, self.lead, self.rect.h());
        if self.rect.w() <= 0.0 {
            min_w
        } else {
            self.rect.w().max(min_w)
        }
    }
    /// The trusted-surface look: lit while open, the menu joined to it.
    pub fn attached(mut self) -> Self {
        self.attached = true;
        self
    }
    /// A slider item moved ([`MenuItem::slider`]).
    pub fn on_slide(mut self, f: impl Fn(usize, f64) + 'static) -> Self {
        self.on_slide = Some(Rc::new(f));
        self
    }
    /// Show a Phosphor glyph (`size` pt, grown with the text size; `color` or `text-secondary`)
    /// instead of the label: a square ghost button em(`size`) + 12 wide, as
    /// tall as its rect. In a row it takes its natural size.
    pub fn icon(mut self, glyph: char, size: f32, color: Option<Color>) -> Self {
        self.icon = Some(TriggerIcon { glyph, size, color, vector: None, tint: None });
        // The glyph grows with the text size where it is drawn: the
        // square around it grows with it.
        let g = crate::theme::size::em(size);
        self.rect.size.w = (g + 12.0).round();
        self.rect.size.h = self.rect.size.h.min(g + 12.0).max(g + 8.0);
        self
    }
    /// A vector icon (`pergola::icon`, viewBox 0..24) instead of a glyph,
    /// `size` pt, grown with the text size; `glyph` is drawn if the geometry is empty.
    pub fn vector_icon(self, geometry: std::sync::Arc<crate::icon::IconGeometry>, glyph: char, size: f32, color: Option<Color>) -> Self {
        let mut b = self.icon(glyph, size, color);
        if !geometry.is_empty() {
            if let Some(ic) = &mut b.icon {
                ic.vector = Some(geometry);
            }
        }
        b
    }
    /// Lit in `color` while open instead of the accent (a status item in
    /// its app's colour); set after the icon. The caller keeps the icon
    /// readable on it (`Color::fill_under`).
    pub fn tint(mut self, color: Color) -> Self {
        if let Some(ic) = &mut self.icon {
            ic.tint = Some(color);
        }
        self
    }
}

impl View for MenuButton {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let r = Rect::new(self.rect.x(), self.rect.y(), self.natural_width(), self.rect.h());
        let opts = TriggerOpts {
            lead: self.lead,
            active: self.active,
            enabled: self.enabled,
            tooltip: self.tooltip.as_deref(),
        };
        trigger_with(ctx, r, &self.label, self.icon.clone(), &self.menu, None, self.attached, opts);
        if self.enabled && self.menu.get().open {
            let pick = self.on_pick.clone();
            let mut m = Menu::new(self.menu.clone(), self.items.clone(), move |i| pick(i));
            m.on_slide = self.on_slide.clone();
            if let Some(h) = self.max_height {
                m = m.max_height(h);
            }
            // Attached shell bar icon menus align to their right edge by default;
            // toolbar icon/label triggers align to their left edge unless overridden.
            let align = self.align.unwrap_or_else(|| {
                if self.attached && self.icon.is_some() {
                    crate::popup::Align::End
                } else {
                    crate::popup::Align::Start
                }
            });
            open_menu_anchored(ctx, m, r, self.attached, self.side, align, self.icon.as_ref().and_then(|i| i.tint));
        }
    }
}

// ── PanelButton ─────────────────────────────────────────────────────────

/// What a panel draws: its content in `inner` (the panel less its
/// padding), window px.
pub type PanelContent = Rc<dyn Fn(&mut Ctx, Rect)>;

/// A button that opens a panel of any content (the bar's volume:
/// a slider and a list of outputs). The same trigger as [`MenuButton`]
/// (label or icon, the attached look); the panel is a floating surface of
/// `size`, padding 12, that hangs from it as a pop-up window. Escape, a
/// press outside or a change of focus closes it.
pub struct PanelButton {
    pub label: String,
    pub open: Mutable<MenuState>,
    pub rect: Rect,
    pub attached: bool,
    pub icon: Option<TriggerIcon>,
    pub size: crate::geom::Size,
    pub tooltip: Option<String>,
    pub align: Option<crate::popup::Align>,
    pub side: crate::popup::Side,
    pub lead: Option<char>,
    pub active: bool,
    pub enabled: bool,
    content: PanelContent,
    /// Its panel is another client's (see [`PanelButton::hosted`]).
    hosted: Option<Rc<dyn Fn(Rect)>>,
}

/// A panel's padding.
pub const PANEL_PADDING: f32 = 12.0;

impl PanelButton {
    pub fn new(label: impl Into<String>, open: Mutable<MenuState>, size: crate::geom::Size, content: impl Fn(&mut Ctx, Rect) + 'static) -> Self {
        Self {
            label: label.into(),
            open,
            rect: Rect::new(0.0, 0.0, 160.0, size::button_height()),
            attached: false,
            icon: None,
            size,
            tooltip: None,
            align: None,
            side: crate::popup::Side::Below,
            lead: None,
            active: false,
            enabled: true,
            content: Rc::new(content),
            hosted: None,
        }
    }

    /// A button whose panel another client draws (a status item's own
    /// panel, which frescod lets it hang from the bar by a grant;
    /// forum-status-items.md §4): a press calls `on_press` with the
    /// button's rect (window pixels) instead of opening one here, and it
    /// is lit while `open` says the panel is open (the caller sets it
    /// from frescod's word).
    pub fn hosted(label: impl Into<String>, open: Mutable<MenuState>, on_press: impl Fn(Rect) + 'static) -> Self {
        let mut b = Self::new(label, open, crate::geom::Size::new(0.0, 0.0), |_: &mut Ctx, _| {});
        b.hosted = Some(Rc::new(on_press));
        b.attached = true;
        b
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
    /// Compact trigger height (`size::button_height_compact()`, `24 pt` at 100%).
    pub fn compact(mut self) -> Self {
        self.rect.size.h = size::button_height_compact();
        self
    }
    /// Tooltip shown after hovering the trigger.
    pub fn tooltip(mut self, t: impl Into<String>) -> Self {
        self.tooltip = Some(t.into());
        self
    }
    /// Horizontal alignment of the panel relative to the trigger.
    pub fn align(mut self, align: crate::popup::Align) -> Self {
        self.align = Some(align);
        self
    }
    /// Which side of the trigger the panel opens on (`Below` by default).
    pub fn side(mut self, side: crate::popup::Side) -> Self {
        self.side = side;
        self
    }
    /// Leading Phosphor glyph drawn before the label.
    pub fn lead(mut self, ch: char) -> Self {
        self.lead = Some(ch);
        self
    }
    /// Toggled-on appearance (`accent_bg()` + `accent_fg()`).
    pub fn active(mut self, on: bool) -> Self {
        self.active = on;
        self
    }
    /// Enable or disable opening the panel.
    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }
    /// Width that fits the trigger's label, optional leading icon, and caret
    /// without colliding.
    pub fn natural_width(&self) -> f32 {
        if self.icon.is_some() {
            return self.rect.w();
        }
        let min_w = labeled_trigger_min_width(&self.label, self.lead, self.rect.h());
        if self.rect.w() <= 0.0 {
            min_w
        } else {
            self.rect.w().max(min_w)
        }
    }
    /// The trusted-surface look: lit while open, the panel joined to it.
    pub fn attached(mut self) -> Self {
        self.attached = true;
        self
    }
    /// A Phosphor glyph instead of the label (see [`MenuButton::icon`]).
    pub fn icon(mut self, glyph: char, size: f32, color: Option<Color>) -> Self {
        self.icon = Some(TriggerIcon { glyph, size, color, vector: None, tint: None });
        // The glyph grows with the text size where it is drawn: the
        // square around it grows with it.
        let g = crate::theme::size::em(size);
        self.rect.size.w = (g + 12.0).round();
        self.rect.size.h = self.rect.size.h.min(g + 12.0).max(g + 8.0);
        self
    }
    /// A vector icon (`pergola::icon`, viewBox 0..24) instead of a glyph,
    /// `size` pt, grown with the text size; `glyph` is drawn if the geometry is empty.
    pub fn vector_icon(self, geometry: std::sync::Arc<crate::icon::IconGeometry>, glyph: char, size: f32, color: Option<Color>) -> Self {
        let mut b = self.icon(glyph, size, color);
        if !geometry.is_empty() {
            if let Some(ic) = &mut b.icon {
                ic.vector = Some(geometry);
            }
        }
        b
    }
    /// Lit in `color` while open instead of the accent (a status item in
    /// its app's colour); set after the icon. The caller keeps the icon
    /// readable on it (`Color::fill_under`).
    pub fn tint(mut self, color: Color) -> Self {
        if let Some(ic) = &mut self.icon {
            ic.tint = Some(color);
        }
        self
    }
}

impl View for PanelButton {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let r = Rect::new(self.rect.x(), self.rect.y(), self.natural_width(), self.rect.h());
        let opts = TriggerOpts {
            lead: self.lead,
            active: self.active,
            enabled: self.enabled,
            tooltip: self.tooltip.as_deref(),
        };
        let edge = trigger_with(ctx, r, &self.label, self.icon.clone(), &self.open, None, self.attached, opts);
        if !self.enabled {
            return;
        }
        if let Some(f) = &self.hosted {
            let f1 = f.clone();
            ctx.on_click(edge, move || f1(r));
            let f2 = f.clone();
            ctx.on_key(edge, move |ev| {
                if let Event::Key { kind: KeyEventKind::Down, key, chars, .. } = ev {
                    if matches!(key, Key::Down | Key::Enter) || (*key == Key::Char && chars == " ") {
                        f2(r);
                    }
                }
            });
            return;
        }
        if !self.open.get().open {
            return;
        }
        let align = self.align.unwrap_or_else(|| {
            if self.attached && self.icon.is_some() {
                crate::popup::Align::End
            } else {
                crate::popup::Align::Start
            }
        });
        let tint = self.icon.as_ref().and_then(|i| i.tint);
        open_panel_anchored(ctx, r, self.size, self.attached, self.side, align, tint, self.open.clone(), self.content.clone());
    }
}

/// A panel's surface (the attached edge when it hangs from a lit button),
/// then its content.
fn panel_body(ctx: &mut Ctx, r: Rect, attached: bool, tint: Option<Color>, open: &Mutable<MenuState>, content: &PanelContent) {
    let t = ctx.theme;
    let body = if attached {
        let e = ctx.add(Node::Rect { rect: r, fill: tint.unwrap_or_else(|| t.accent_fill()), radius: radius::MD });
        ctx.tree.insert(Some(e), Node::Rect { rect: inflate(r, -ATTACHED_EDGE), fill: t.bg_elevated(), radius: radius::MD - ATTACHED_EDGE })
    } else {
        surface(ctx, r, radius::MD)
    };
    ctx.autofocus(body);
    ctx.on_click(body, || {});
    let o = open.clone();
    ctx.on_key(body, move |ev| {
        if matches!(ev, Event::Key { kind: KeyEventKind::Down, key: Key::Escape, .. }) {
            o.set(MenuState::default());
        }
    });
    content(ctx, inflate(r, -PANEL_PADDING));
}

// ── Dialog ──────────────────────────────────────────────────────────────

/// One of a dialog's buttons; the last is the primary one (§14.2).
pub struct DialogButton {
    pub label: String,
    pub destructive: bool,
    pub action: Arc<dyn Fn() + Send + Sync>,
}

impl DialogButton {
    pub fn new(label: impl Into<String>, action: impl Fn() + Send + Sync + 'static) -> Self {
        Self { label: label.into(), destructive: false, action: Arc::new(action) }
    }
    pub fn destructive(mut self) -> Self {
        self.destructive = true;
        self
    }
}

/// A modal dialog over a scrim, centred in `within` (the window's rect).
/// Escape and a press on the scrim cancel it (they close it and call
/// nothing); a button closes it and runs its action.
pub struct Dialog {
    pub open: Mutable<bool>,
    pub title: String,
    pub body: String,
    pub buttons: Vec<DialogButton>,
    pub within: Rect,
    pub width: f32,
}

impl Dialog {
    pub fn new(open: Mutable<bool>, within: Rect, title: impl Into<String>, body: impl Into<String>, buttons: Vec<DialogButton>) -> Self {
        Self { open, title: title.into(), body: body.into(), buttons, within, width: 400.0 }
    }
}

impl View for Dialog {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        if !self.open.get() {
            return;
        }
        let t = ctx.theme;
        let scrim = ctx.add(Node::Rect { rect: EVERYWHERE, fill: t.scrim(), radius: 0.0 });
        let o = self.open.clone();
        ctx.on_click(scrim, move || o.set(false));

        // Laid out: a column the size of `within` centres the body; the
        // body is a padded column (title, text, then the buttons' row).
        let w = self.width.min(self.within.w() - 2.0 * space::LG);
        let o = self.open.clone();
        let centre = ctx.push(Node::stack(Axis::Vertical, self.within, 0.0));
        ctx.set_flex(centre, FlexStyle { justify: Justify::Center, align: Align::Center, ..FlexStyle::default() });
        ctx.on_click(centre, move || o.set(false));
        let body = ctx.push(Node::stack(Axis::Vertical, Rect::new(0.0, 0.0, w, 0.0), space::LG));
        ctx.set_flex(body, FlexStyle { padding: space::LG, ..FlexStyle::default() });
        let inset = |d: f32| FlexStyle { absolute_inset: Some([Some(d), Some(d), Some(d), Some(d)]), ..FlexStyle::default() };
        let edge = ctx.add(Node::Rect { rect: Rect::ZERO_SIZED, fill: t.border_default(), radius: radius::LG });
        ctx.set_flex(edge, inset(0.0));
        let fill = ctx.add(Node::Rect { rect: Rect::ZERO_SIZED, fill: t.bg_elevated(), radius: radius::LG - stroke::DEFAULT });
        ctx.set_flex(fill, inset(stroke::DEFAULT));
        ctx.autofocus(body);
        ctx.on_click(body, || {});
        let o = self.open.clone();
        ctx.on_key(body, move |ev| {
            if matches!(ev, Event::Key { kind: KeyEventKind::Down, key: Key::Escape, .. }) {
                o.set(false);
            }
        });
        ctx.push(Node::stack(Axis::Vertical, Rect::ZERO_SIZED, space::SM));
        ctx.add(Node::Text { rect: Rect::ZERO_SIZED, content: self.title.clone(), style: text(t.text_primary(), type_size::LG, font::SANS, Weight::Semibold) });
        ctx.paragraph(self.body.clone(), text(t.text_secondary(), type_size::SM, font::SANS, Weight::Regular));
        ctx.pop();

        // Buttons bottom right, primary last.
        let row = ctx.push(Node::stack(Axis::Horizontal, Rect::ZERO_SIZED, space::XS));
        ctx.set_flex(row, FlexStyle { justify: Justify::End, align: Align::Baseline, ..FlexStyle::default() });
        let last = self.buttons.len().saturating_sub(1);
        for (i, b) in self.buttons.iter().enumerate() {
            let (o, act) = (self.open.clone(), b.action.clone());
            let btn = if i == last && b.destructive {
                Button::destructive(b.label.clone())
            } else if i == last {
                Button::primary(b.label.clone())
            } else {
                Button::secondary(b.label.clone())
            };
            ctx.place(btn.on_click(move || {
                o.set(false);
                act();
            }));
        }
        ctx.pop();
        ctx.pop();
        ctx.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_menu_is_as_wide_as_its_widest_item() {
        crate::text::clear_measurer();
        let short = Menu::new(Mutable::new(MenuState::default()), vec![MenuItem::new("Copy")], |_| {});
        let long = Menu::new(Mutable::new(MenuState::default()), vec![MenuItem::new("Fake Pad · held by game — Take back")], |_| {});
        assert!(short.natural_width() < 160.0);
        assert!(long.natural_width() > 160.0 && long.natural_width() <= MENU_MAX_W);
    }
    use crate::app::App;
    use crate::event::Modifiers;
    use crate::geom::Point;
    use std::sync::atomic::AtomicBool;

    fn key(app: &mut App<impl View>, k: Key) {
        app.handle_event(Event::Key { kind: KeyEventKind::Down, key: k, modifiers: Modifiers::default(), chars: String::new() });
        app.tick();
    }

    fn click(app: &mut App<impl View>, x: f32, y: f32) {
        app.handle_event(Event::PointerDown { at: Point::new(x, y) });
        app.handle_event(Event::PointerUp { at: Point::new(x, y) });
        app.tick();
    }

    struct Form {
        value: Mutable<usize>,
        menu: Mutable<MenuState>,
    }
    impl View for Form {
        #[cfg_attr(debug_assertions, track_caller)]
        fn render(&self, ctx: &mut Ctx) {
            ctx.widget_site();
            Dropdown::new(self.value.clone(), self.menu.clone(), ["Daily", "Weekly", "Never"]).at(10.0, 10.0).render(ctx);
        }
    }

    fn form() -> (App<Form>, Mutable<usize>, Mutable<MenuState>) {
        let d = Arc::new(AtomicBool::new(true));
        let value = Mutable::with_dirty(0usize, d.clone());
        let menu = Mutable::with_dirty(MenuState::default(), d.clone());
        let mut app = App::new_with_flag(Form { value: value.clone(), menu: menu.clone() }, d);
        app.tick();
        (app, value, menu)
    }

    #[test]
    fn a_dropdown_opens_picks_and_gives_focus_back() {
        let (mut app, value, menu) = form();
        key(&mut app, Key::Tab);
        let button = app.focused();
        key(&mut app, Key::Down);
        assert!(menu.get().open);
        assert_ne!(app.focused(), button, "the menu took focus");
        key(&mut app, Key::Down);
        key(&mut app, Key::Down);
        key(&mut app, Key::Enter);
        assert_eq!(value.get(), 2);
        assert!(!menu.get().open);
        app.tick();
        assert_eq!(app.focused(), button, "focus is back on the dropdown");
    }

    #[test]
    fn a_click_on_an_item_picks_it_and_a_click_outside_closes() {
        let (mut app, value, menu) = form();
        click(&mut app, 20.0, 20.0);
        assert!(menu.get().open);
        // Second item: below the button (32) + gap (4) + inset (4) + one row.
        let y = 10.0 + size::button_height() + MENU_GAP + MENU_INSET + size::menu_item() * 1.5;
        click(&mut app, 30.0, y);
        assert_eq!(value.get(), 1);
        click(&mut app, 20.0, 20.0);
        assert!(menu.get().open);
        click(&mut app, 600.0, 400.0);
        assert!(!menu.get().open, "outside closes");
        assert_eq!(value.get(), 1, "and picks nothing");
    }

    #[test]
    fn in_a_window_the_list_is_a_pop_up_that_frescod_takes_down() {
        let (mut app, value, menu) = form();
        app.set_popups(true);
        app.tick();
        click(&mut app, 20.0, 20.0);
        assert!(menu.get().open);
        let pops: Vec<_> = app.tree().popups().map(|(id, s)| (id, *s)).collect();
        assert_eq!(pops.len(), 1);
        let (root, spec) = pops[0];
        // Hanging from the button, the gap inside the anchor.
        let h = size::button_height();
        assert_eq!(spec.anchor, Rect::new(10.0, 10.0 - MENU_GAP, 180.0, h + 2.0 * MENU_GAP));
        assert_eq!((spec.side, spec.align, spec.grab), (crate::popup::Side::Below, crate::popup::Align::Start, true));
        let r = app.tree().get(root).unwrap().rect();
        assert_eq!((r.x(), r.y()), (10.0, 10.0 + h + MENU_GAP));
        // No press-catcher: frescod keeps the outside press.
        assert_eq!(app.tree().roots().count(), 4, "the dropdown's halo, ring and edge, and the pop-up");
        // Items work as before (input arrives in tree coordinates).
        let y = r.y() + MENU_INSET + size::menu_item() * 1.5;
        click(&mut app, 30.0, y);
        assert_eq!(value.get(), 1);
        assert_eq!(app.tree().popups().count(), 0);
        // Dismissed by frescod: closed, nothing picked.
        click(&mut app, 20.0, 20.0);
        let root = app.tree().popups().next().unwrap().0;
        app.popup_dismissed(root);
        app.tick();
        assert!(!menu.get().open);
        assert_eq!(value.get(), 1);
    }

    struct Long {
        value: Mutable<usize>,
        menu: Mutable<MenuState>,
    }
    impl View for Long {
        #[cfg_attr(debug_assertions, track_caller)]
        fn render(&self, ctx: &mut Ctx) {
            ctx.widget_site();
            let options: Vec<String> = (0..10).map(|i| format!("Option {i}")).collect();
            Dropdown::new(self.value.clone(), self.menu.clone(), options).at(10.0, 10.0).render(ctx);
        }
    }

    /// frescod gave the list less height than it asked (the screen had
    /// no more room): the items scroll in it, by the arrows and the wheel,
    /// and none is cut (fresco-popups.md §4).
    #[test]
    fn a_list_frescod_shrank_scrolls_within_what_it_got() {
        let d = Arc::new(AtomicBool::new(true));
        let (value, menu) = (Mutable::with_dirty(0usize, d.clone()), Mutable::with_dirty(MenuState::default(), d.clone()));
        let mut app = App::new_with_flag(Long { value: value.clone(), menu: menu.clone() }, d);
        app.set_popups(true);
        app.tick();
        click(&mut app, 20.0, 20.0);
        let root = app.tree().popups().next().unwrap().0;
        let asked = app.tree().get(root).unwrap().rect();
        let room = MENU_INSET * 2.0 + 4.0 * size::menu_item() + 3.0;
        app.popup_placed(root, Some(room));
        app.tick();
        let shown = |app: &App<Long>| -> Vec<(String, Rect)> {
            app.tree().iter().filter_map(|(_, n)| match n {
                // The list's, not the dropdown's own label above it.
                Node::Text { content, rect, .. } if content.starts_with("Option") && rect.y() > 10.0 + size::button_height() => Some((content.clone(), *rect)),
                _ => None,
            }).collect()
        };
        let v = shown(&app);
        assert_eq!(v.iter().map(|(c, _)| c.as_str()).collect::<Vec<_>>(), ["Option 0", "Option 1", "Option 2", "Option 3"]);
        for (c, r) in &v {
            assert!(r.y() >= asked.y() && r.y() + r.h() <= asked.y() + room, "{c} at {r:?} inside {room}");
        }
        // The arrows walk past the bottom: the list follows.
        for _ in 0..6 {
            key(&mut app, Key::Down);
        }
        assert_eq!(menu.get().highlight, Some(5));
        let v = shown(&app);
        assert!(v.iter().any(|(c, _)| c == "Option 5") && !v.iter().any(|(c, _)| c == "Option 0"), "{v:?}");
        for (c, r) in &v {
            assert!(r.y() >= asked.y() && r.y() + r.h() <= asked.y() + room, "{c} at {r:?}");
        }
        // The wheel takes it to the end, and no further.
        for _ in 0..10 {
            let at = Point::new(30.0, asked.y() + 10.0);
            app.handle_event(Event::Scroll { at: Some(at), dx: 0.0, dy: 8.0, modifiers: Modifiers::default(), phase: crate::event::ScrollPhase::None });
            app.tick();
        }
        let v = shown(&app);
        assert_eq!(v.last().map(|(c, _)| c.as_str()), Some("Option 9"), "{v:?}");
        assert_eq!(v.len(), 4);
        // Given all it asked again: everything shows.
        app.popup_placed(root, None);
        app.tick();
        assert_eq!(shown(&app).len(), 10);
        let _ = value;
    }

    struct Tall {
        menu: Mutable<MenuState>,
    }
    impl View for Tall {
        #[cfg_attr(debug_assertions, track_caller)]
        fn render(&self, ctx: &mut Ctx) {
            ctx.widget_site();
            let items: Vec<MenuItem> = (0..200).map(|i| MenuItem::new(format!("Item {i}"))).collect();
            MenuButton::new("Data", self.menu.clone(), items, |_| {}).at(10.0, 10.0).width(80.0).max_height(240.0).render(ctx);
        }
    }

    /// A menu longer than the window's room, drawn inside the window (no
    /// pop-ups): it keeps to its most height and scrolls, by arrows and wheel.
    #[test]
    fn a_menu_with_a_most_height_scrolls_inside_the_window() {
        let d = Arc::new(AtomicBool::new(true));
        let menu = Mutable::with_dirty(MenuState::default(), d.clone());
        let mut app = App::new_with_flag(Tall { menu: menu.clone() }, d);
        app.tick();
        click(&mut app, 20.0, 20.0);
        assert!(menu.get().open);
        let shown = |app: &App<Tall>| -> Vec<(String, Rect)> {
            app.tree().iter().filter_map(|(_, n)| match n {
                Node::Text { content, rect, .. } if content.starts_with("Item ") => Some((content.clone(), *rect)),
                _ => None,
            }).collect()
        };
        let v = shown(&app);
        assert!(!v.is_empty() && v.len() < 20, "{} items drawn", v.len());
        let bottom = v.iter().map(|(_, r)| r.y() + r.h()).fold(0.0, f32::max);
        let top = v.iter().map(|(_, r)| r.y()).fold(f32::MAX, f32::min);
        assert!(bottom - top <= 240.0, "{top}..{bottom}");
        for _ in 0..30 {
            key(&mut app, Key::Down);
        }
        let v = shown(&app);
        assert!(v.iter().any(|(c, _)| c == "Item 29") && !v.iter().any(|(c, _)| c == "Item 0"), "{v:?}");
        for _ in 0..400 {
            app.handle_event(Event::Scroll { at: Some(Point::new(30.0, top + 10.0)), dx: 0.0, dy: 8.0, modifiers: Modifiers::default(), phase: crate::event::ScrollPhase::None });
            app.tick();
        }
        assert_eq!(shown(&app).last().map(|(c, _)| c.as_str()), Some("Item 199"));
    }

    /// The pointer and the keys share one highlight: moving onto an item
    /// moves it there, and the arrows go on from it.
    #[test]
    fn the_pointer_and_the_arrows_share_one_highlight() {
        let (mut app, _value, menu) = form();
        click(&mut app, 20.0, 20.0);
        let lit = |app: &App<Form>| {
            let sel = crate::theme::Semantic::LIGHT.selection_bg();
            app.tree().iter().filter(|(_, n)| matches!(n, Node::Rect { fill, .. } if *fill == sel)).count()
        };
        let y0 = 10.0 + size::button_height() + MENU_GAP + MENU_INSET;
        app.handle_event(Event::PointerMove { at: Point::new(30.0, y0 + size::menu_item() * 0.5) });
        app.tick();
        app.tick();
        assert_eq!(menu.get().highlight, Some(0), "the pointer moved it");
        assert_eq!(lit(&app), 1);
        key(&mut app, Key::Down);
        assert_eq!(menu.get().highlight, Some(1), "the arrow goes on from it");
        assert_eq!(lit(&app), 1, "one highlight, though the pointer is still over the first");
    }

    struct Headed {
        menu: Mutable<MenuState>,
    }
    impl View for Headed {
        #[cfg_attr(debug_assertions, track_caller)]
        fn render(&self, ctx: &mut Ctx) {
            ctx.widget_site();
            let mut items = vec![MenuItem::new("Heading").enabled(false)];
            items.extend((1..10).map(|i| MenuItem::new(format!("Item {i}"))));
            MenuButton::new("Menu", self.menu.clone(), items, |_| {}).at(10.0, 10.0).render(ctx);
        }
    }

    /// Scrolled to the bottom, Up wraps back past the top: the greyed
    /// heading above the first item shows again.
    #[test]
    fn up_to_the_first_item_shows_what_is_above_it() {
        let d = Arc::new(AtomicBool::new(true));
        let menu = Mutable::with_dirty(MenuState::default(), d.clone());
        let mut app = App::new_with_flag(Headed { menu: menu.clone() }, d);
        app.set_popups(true);
        app.tick();
        key(&mut app, Key::Tab);
        key(&mut app, Key::Down);
        let root = app.tree().popups().next().unwrap().0;
        app.popup_placed(root, Some(MENU_INSET * 2.0 + 4.0 * size::menu_item() + 3.0));
        app.tick();
        let heading = |app: &App<Headed>| app.tree().iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content == "Heading"));
        assert!(heading(&app));
        // Down to the last item, then on round to the first.
        for _ in 0..9 {
            key(&mut app, Key::Down);
        }
        assert_eq!(menu.get().highlight, Some(9));
        assert!(!heading(&app), "scrolled away");
        key(&mut app, Key::Down);
        assert_eq!(menu.get().highlight, Some(1));
        assert!(heading(&app), "the heading above the first item shows again");
        assert_eq!(menu.get().first, 0);
    }

    struct Bar {
        menu: Mutable<MenuState>,
        picked: Rc<std::cell::Cell<Option<usize>>>,
    }
    impl View for Bar {
        #[cfg_attr(debug_assertions, track_caller)]
        fn render(&self, ctx: &mut Ctx) {
            ctx.widget_site();
            let p = self.picked.clone();
            MenuButton::new("Controller", self.menu.clone(), vec![MenuItem::new("Pair"), MenuItem::new("Forget")], move |i| p.set(Some(i)))
                .at(10.0, 0.0)
                .attached()
                .render(ctx);
        }
    }

    #[test]
    fn an_attached_menu_button_lights_up_and_its_menu_joins_it() {
        let d = Arc::new(AtomicBool::new(true));
        let menu = Mutable::with_dirty(MenuState::default(), d.clone());
        let picked = Rc::new(std::cell::Cell::new(None));
        let mut app = App::new_with_flag(Bar { menu: menu.clone(), picked: picked.clone() }, d);
        app.set_popups(true);
        app.tick();
        let t = app.theme;
        let lit = |app: &App<Bar>| app.tree().iter().any(|(_, n)| matches!(n, Node::Rect { fill, .. } if *fill == t.accent_fill()));
        assert!(!lit(&app), "closed: an ordinary button");
        click(&mut app, 20.0, 10.0);
        assert!(menu.get().open);
        assert!(lit(&app), "open: filled with the accent");
        let (root, spec) = app.tree().popups().next().map(|(id, s)| (id, *s)).unwrap();
        let h = size::button_height();
        assert_eq!(spec.anchor, Rect::new(10.0, 0.0, 160.0, h), "no gap");
        assert_eq!(app.tree().get(root).unwrap().rect().y(), h, "it hangs from the button");
        click(&mut app, 30.0, h + MENU_INSET + size::menu_item() * 1.5);
        assert_eq!(picked.get(), Some(1));
        assert!(!lit(&app), "closed again");
    }

    struct IconBar {
        menu: Mutable<MenuState>,
    }
    impl View for IconBar {
        #[cfg_attr(debug_assertions, track_caller)]
        fn render(&self, ctx: &mut Ctx) {
            ctx.widget_site();
            let row = ctx.push(Node::stack(crate::geom::Axis::Horizontal, Rect::new(0.0, 0.0, 400.0, 32.0), 8.0));
            ctx.set_flex(row, FlexStyle { justify: Justify::End, align: Align::Center, ..FlexStyle::default() });
            let b = MenuButton::new("Controllers", self.menu.clone(), vec![MenuItem::new("Fake Pad")], |_| {})
                .icon(crate::widgets::phosphor::GAME_CONTROLLER, 15.0, None)
                .attached();
            ctx.place(b);
            ctx.pop();
        }
    }

    #[test]
    fn an_icon_menu_button_in_a_laid_out_row_hangs_its_menu_from_where_layout_put_it() {
        let d = Arc::new(AtomicBool::new(true));
        let menu = Mutable::with_dirty(MenuState::default(), d.clone());
        let mut app = App::new_with_flag(IconBar { menu: menu.clone() }, d);
        app.set_popups(true);
        app.tick();
        // 27 square, at the row's end, centred in its 32.
        click(&mut app, 386.0, 16.0);
        assert!(menu.get().open);
        let (root, spec) = app.tree().popups().next().map(|(id, s)| (id, *s)).unwrap();
        assert_eq!(spec.anchor, Rect::new(373.0, 3.0, 27.0, 27.0));
        assert_eq!(spec.align, crate::popup::Align::End);
        let r = app.tree().get(root).unwrap().rect();
        assert_eq!((r.x() + r.w(), r.y()), (400.0, 30.0), "right edges line up, no gap");
    }

    struct Volume {
        open: Mutable<MenuState>,
        level: Mutable<f64>,
        out: Mutable<usize>,
    }
    impl View for Volume {
        #[cfg_attr(debug_assertions, track_caller)]
        fn render(&self, ctx: &mut Ctx) {
            ctx.widget_site();
            let (level, out) = (self.level.clone(), self.out.clone());
            PanelButton::new("Volume", self.open.clone(), crate::geom::Size::new(240.0, 120.0), move |ctx, r| {
                crate::widgets::Slider::new(level.clone(), 0.0, 1.0).at(r.x(), r.y()).width(r.w()).render(ctx);
                crate::widgets::RadioGroup::new(out.clone(), ["Speakers", "Headphones"]).at(r.x(), r.y() + 32.0).render(ctx);
            })
            .icon(crate::widgets::phosphor::SPEAKER_SIMPLE_HIGH, 15.0, None)
            .at(300.0, 0.0)
            .attached()
            .render(ctx);
        }
    }

    #[test]
    fn a_panel_button_hangs_any_content_from_its_lit_button() {
        let d = Arc::new(AtomicBool::new(true));
        let open = Mutable::with_dirty(MenuState::default(), d.clone());
        let level = Mutable::with_dirty(0.5f64, d.clone());
        let out = Mutable::with_dirty(0usize, d.clone());
        let mut app = App::new_with_flag(Volume { open: open.clone(), level: level.clone(), out: out.clone() }, d);
        app.set_popups(true);
        app.tick();
        click(&mut app, 310.0, 10.0);
        assert!(open.get().open);
        let (root, spec) = app.tree().popups().next().map(|(id, s)| (id, *s)).unwrap();
        assert_eq!((spec.side, spec.align), (crate::popup::Side::Below, crate::popup::Align::End));
        let r = app.tree().get(root).unwrap().rect();
        assert_eq!((r.x() + r.w(), r.y(), r.w(), r.h()), (327.0, 27.0, 240.0, 120.0));
        // The content works inside: the slider's track, near its right end.
        let (x0, y0) = (r.x() + PANEL_PADDING, r.y() + PANEL_PADDING);
        click(&mut app, x0 + 0.9 * (r.w() - 2.0 * PANEL_PADDING), y0 + 8.0);
        assert!(level.get() > 0.8, "{}", level.get());
        assert!(open.get().open, "a press inside keeps it open");
        // Escape closes it.
        key(&mut app, Key::Tab);
        app.handle_event(Event::Key { kind: KeyEventKind::Down, key: Key::Escape, modifiers: Default::default(), chars: String::new() });
        app.tick();
        assert!(!open.get().open);
    }

    struct Status {
        menu: Mutable<MenuState>,
        level: Mutable<f64>,
        log: Rc<std::cell::RefCell<Vec<String>>>,
    }
    impl View for Status {
        #[cfg_attr(debug_assertions, track_caller)]
        fn render(&self, ctx: &mut Ctx) {
            ctx.widget_site();
            let items = vec![
                MenuItem::slider("Level", self.level.get()),
                MenuItem::new("Mute").checked(true),
                MenuItem::new("Speakers").radio(true).separated(),
                MenuItem::new("Headphones").radio(false),
            ];
            let (log, level) = (self.log.clone(), self.level.clone());
            let l2 = self.log.clone();
            MenuButton::new("Sound", self.menu.clone(), items, move |i| l2.borrow_mut().push(format!("pick {i}")))
                .on_slide(move |i, v| {
                    log.borrow_mut().push(format!("slide {i} {v:.2}"));
                    level.set(v);
                })
                .render(ctx);
        }
    }

    #[test]
    fn menu_items_can_be_checks_radios_and_sliders() {
        let d = Arc::new(AtomicBool::new(true));
        let menu = Mutable::with_dirty(MenuState::default(), d.clone());
        let level = Mutable::with_dirty(0.5f64, d.clone());
        let log = Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut app = App::new_with_flag(Status { menu: menu.clone(), level: level.clone(), log: log.clone() }, d);
        app.tick();
        click(&mut app, 20.0, 10.0);
        assert!(menu.get().open);
        let tree = app.tree();
        // Labels after the mark gutter; a dot on the chosen radio.
        let dots = tree.iter().filter(|(_, n)| matches!(n, Node::Rect { rect, radius, .. } if *radius == 3.0 && rect.w() == 6.0)).count();
        assert_eq!(dots, 1);
        // Arrow onto the slider: Right moves it, Enter does not close.
        key(&mut app, Key::Down);
        key(&mut app, Key::Right);
        key(&mut app, Key::Enter);
        assert!(menu.get().open, "Enter on a slider picks nothing");
        assert_eq!(*log.borrow(), ["slide 0 0.55"]);
        assert_eq!(level.get(), 0.55);
        // A radio item picks and closes.
        key(&mut app, Key::Down);
        key(&mut app, Key::Down);
        key(&mut app, Key::Down);
        key(&mut app, Key::Enter);
        assert!(!menu.get().open);
        assert_eq!(log.borrow().last().unwrap(), "pick 3");
    }

    #[test]
    fn arrows_skip_disabled_items_and_escape_closes() {
        let items = vec![MenuItem::new("New"), MenuItem::new("Save").enabled(false), MenuItem::new("Close").separated()];
        assert_eq!(Menu::step(&items, Some(0), 1), Some(2));
        assert_eq!(Menu::step(&items, Some(2), 1), Some(0));
        assert_eq!(Menu::step(&items, None, -1), Some(2));
        let (mut app, _, menu) = form();
        click(&mut app, 20.0, 20.0);
        key(&mut app, Key::Escape);
        assert!(!menu.get().open);
    }

    struct Confirm {
        open: Mutable<bool>,
        done: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl View for Confirm {
        #[cfg_attr(debug_assertions, track_caller)]
        fn render(&self, ctx: &mut Ctx) {
            ctx.widget_site();
            let d = self.done.clone();
            Dialog::new(
                self.open.clone(),
                Rect::new(0.0, 0.0, 800.0, 600.0),
                "Delete 3 messages?",
                "They move to Trash.",
                vec![DialogButton::new("Cancel", || {}), DialogButton::new("Delete", move || { d.fetch_add(1, std::sync::atomic::Ordering::SeqCst); }).destructive()],
            )
            .render(ctx);
        }
    }

    #[test]
    fn a_dialog_cancels_on_escape_and_on_the_scrim_and_runs_its_button() {
        let d = Arc::new(AtomicBool::new(true));
        let open = Mutable::with_dirty(true, d.clone());
        let done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut app = App::new_with_flag(Confirm { open: open.clone(), done: done.clone() }, d);
        app.tick();
        app.tick();
        assert!(app.focused().is_some(), "the dialog took focus");
        // Tab to a button: Escape still reaches the dialog.
        key(&mut app, Key::Tab);
        key(&mut app, Key::Escape);
        assert!(!open.get());
        open.set(true);
        app.tick();
        click(&mut app, 5.0, 5.0);
        assert!(!open.get(), "the scrim cancels");
        assert_eq!(done.load(std::sync::atomic::Ordering::SeqCst), 0);
        open.set(true);
        app.tick();
        app.tick();
        // Tab to the last (primary) button and press Enter.
        key(&mut app, Key::Tab);
        key(&mut app, Key::Tab);
        key(&mut app, Key::Enter);
        assert_eq!(done.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(!open.get());
    }

    #[test]
    fn menu_and_panel_button_side_above_align_and_disabled() {
        let d = Arc::new(AtomicBool::new(true));
        let zoom_menu = Mutable::with_dirty(MenuState::opened(None), d.clone());
        let icon_menu = Mutable::with_dirty(MenuState::opened(None), d.clone());
        let panel_open = Mutable::with_dirty(MenuState::opened(None), d.clone());
        let disabled_menu = Mutable::with_dirty(MenuState::default(), d.clone());

        struct Harness {
            zoom_menu: Mutable<MenuState>,
            icon_menu: Mutable<MenuState>,
            panel_open: Mutable<MenuState>,
            disabled_menu: Mutable<MenuState>,
        }
        impl View for Harness {
            fn render(&self, ctx: &mut Ctx) {
                MenuButton::new("100%", self.zoom_menu.clone(), vec![MenuItem::new("50%"), MenuItem::new("100%"), MenuItem::new("200%")], |_| {})
                    .compact()
                    .side(crate::popup::Side::Above)
                    .align(crate::popup::Align::End)
                    .tooltip("Zoom presets")
                    .at(300.0, 690.0)
                    .width(64.0)
                    .render(ctx);
                MenuButton::new("More", self.icon_menu.clone(), vec![MenuItem::new("A")], |_| {})
                    .icon(crate::widgets::phosphor::DOTS_THREE, 16.0, None)
                    .at(20.0, 10.0)
                    .render(ctx);
                PanelButton::new("Borders", self.panel_open.clone(), crate::geom::Size::new(160.0, 90.0), |ctx, inner| {
                    ctx.add(Node::Rect { rect: inner, fill: ctx.theme.bg_canvas(), radius: 0.0 });
                })
                .compact()
                .lead(crate::widgets::phosphor::GRID_FOUR)
                .active(true)
                .side(crate::popup::Side::Above)
                .at(500.0, 690.0)
                .width(90.0)
                .render(ctx);
                MenuButton::new("Format", self.disabled_menu.clone(), vec![MenuItem::new("Bold")], |_| {})
                    .enabled(false)
                    .at(100.0, 10.0)
                    .width(64.0)
                    .render(ctx);
            }
        }

        let mut app = App::new_with_flag(
            Harness {
                zoom_menu: zoom_menu.clone(),
                icon_menu: icon_menu.clone(),
                panel_open: panel_open.clone(),
                disabled_menu: disabled_menu.clone(),
            },
            d,
        );
        app.tick();

        let zoom_item = app.tree().iter().find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == "50%" => Some(*rect),
            _ => None,
        }).expect("zoom menu item must render");
        assert!(zoom_item.y() + zoom_item.h() < 690.0, "Side::Above menu must open above trigger: {zoom_item:?}");

        let more_item = app.tree().iter().find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == "A" => Some(*rect),
            _ => None,
        }).expect("icon menu item must render");
        assert!(more_item.x() >= 20.0, "non-attached icon MenuButton must align Start: {more_item:?}");

        let panel_r = app.tree().iter().find_map(|(_, n)| match n {
            Node::Rect { rect, .. } if (rect.w() - 160.0).abs() < 0.5 && (rect.h() - 90.0).abs() < 0.5 => Some(*rect),
            _ => None,
        }).expect("Side::Above PanelButton overlay must render");
        assert!((panel_r.y() - 596.0).abs() < 0.5, "expected panel at y=596, got {panel_r:?}");

        let fmt_w = MenuButton::new("Format", Mutable::new(MenuState::default()), vec![], |_| {}).width(64.0).natural_width();
        let label_w = Node::measure_text("Format", &text(Color::TRANSPARENT, type_size::MD, font::SANS, Weight::Medium)).w;
        assert!(fmt_w >= label_w + 2.0 * space::SM + 16.0, "Format MenuButton must leave room for caret: w={fmt_w}, label_w={label_w}");

        click(&mut app, 120.0, 20.0);
        assert!(!disabled_menu.get().open);
    }
}
