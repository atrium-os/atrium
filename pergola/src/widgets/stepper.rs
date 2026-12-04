//! `Stepper` — compact `[ − | value | + ]` numeric control
//! (docs/spec/officina-ui.md §4.3.3).
//!
//! Renders `28 px` default / `24 px` compact (`radius::XS`, `1 px border_strong`,
//! `font::MONO` `13 pt` value) with `min`/`max`/`step` clamping, mouse wheel and
//! arrow-key stepping, optional suffix (`"pt"`, `"%"`, `"°"`, `"in"`), and
//! optional click-to-edit inline [`TextField`].

use std::rc::Rc;

use crate::event::{Event, Key};
use crate::geom::{Rect, Size};
use crate::interaction::ScrollKind;
use crate::node::{Node, TextStyle};
use crate::reactive::Mutable;
use crate::text_edit::TextEdit;
use crate::theme::{font, radius, size, stroke, type_size, Weight};
use crate::view::{Ctx, View, Widget};
use crate::widgets::phosphor;
use crate::widgets::text_field::TextField;
use crate::Color;

/// Default stepper height (28 pt at 100%).
pub const STEPPER_H: f32 = 28.0;
/// Default stepper width (84 pt at 100%).
pub const STEPPER_W: f32 = 84.0;
/// Width of each `−` / `+` step zone.
pub const STEP_BTN_W: f32 = 20.0;

fn inflate(r: Rect, d: f32) -> Rect {
    Rect::new(r.x() - d, r.y() - d, r.w() + 2.0 * d, r.h() + 2.0 * d)
}

fn clamp_and_clean(v: f64, min: f64, max: f64, precision: usize) -> f64 {
    let clamped = v.clamp(min, max);
    let factor = 10f64.powi(precision.min(6) as i32);
    let rounded = (clamped * factor).round() / factor;
    if rounded == 0.0 { 0.0 } else { rounded.clamp(min, max) }
}

fn format_value(v: f64, precision: usize, suffix: &str) -> String {
    let num = if precision == 0 {
        format!("{:.0}", v.round())
    } else {
        format!("{v:.precision$}")
    };
    if suffix.is_empty() {
        num
    } else if suffix.starts_with(' ') || suffix == "%" || suffix == "°" {
        format!("{num}{suffix}")
    } else {
        format!("{num} {suffix}")
    }
}

/// Compact `[ − | value | + ]` numeric stepper.
pub struct Stepper {
    pub value: Mutable<f64>,
    pub min: f64,
    pub max: f64,
    pub step: f64,
    pub precision: usize,
    pub suffix: String,
    pub rect: Rect,
    pub enabled: bool,
    pub tooltip: Option<String>,
    editable: Option<(Mutable<TextEdit>, Mutable<bool>)>,
    on_change: Option<Rc<dyn Fn(f64)>>,
}

impl Stepper {
    pub fn new(value: Mutable<f64>, min: f64, max: f64, step: f64) -> Self {
        let (lo, hi) = if min <= max { (min, max) } else { (max, min) };
        let step = if step > 0.0 && step.is_finite() { step } else { 1.0 };
        let precision = if (step - step.round()).abs() < 1e-6 { 0 } else { 1 };
        Self {
            value,
            min: lo,
            max: hi,
            step,
            precision,
            suffix: String::new(),
            rect: Rect::new(0.0, 0.0, STEPPER_W, size::em(STEPPER_H)),
            enabled: true,
            tooltip: None,
            editable: None,
            on_change: None,
        }
    }

    /// Stateless convenience constructor for command-dispatch views (e.g.
    /// `officina-chrome` ribbon clusters) that hold numeric state externally.
    pub fn stateless(
        value: f64,
        min: f64,
        max: f64,
        step: f64,
        on_change: impl Fn(f64) + 'static,
    ) -> Self {
        Self::new(Mutable::new(value), min, max, step).on_change(on_change)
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

    /// Unit suffix appended to the displayed value (e.g. `"pt"`, `"%"`, `"°"`, `"in"`).
    pub fn suffix(mut self, s: impl Into<String>) -> Self {
        self.suffix = s.into();
        self
    }

    /// Decimal places to format (defaults to `0` for integer steps, `1` for fractional steps).
    pub fn precision(mut self, places: usize) -> Self {
        self.precision = places.min(6);
        self
    }

    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }

    pub fn tooltip(mut self, tip: impl Into<String>) -> Self {
        self.tooltip = Some(tip.into());
        self
    }

    /// Enable click-to-edit inline text entry using caller-owned edit state.
    pub fn editable(mut self, edit: Mutable<TextEdit>, editing: Mutable<bool>) -> Self {
        self.editable = Some((edit, editing));
        self
    }

    pub fn on_change(mut self, f: impl Fn(f64) + 'static) -> Self {
        self.on_change = Some(Rc::new(f));
        self
    }

    fn apply_step(
        value: &Mutable<f64>,
        delta: f64,
        min: f64,
        max: f64,
        precision: usize,
        cb: &Option<Rc<dyn Fn(f64)>>,
    ) {
        let raw = value.get();
        let cur = if raw.is_finite() { raw } else { min };
        let next = clamp_and_clean(cur + delta, min, max, precision);
        if !raw.is_finite() || (next - cur).abs() > 1e-9 || cur < min || cur > max {
            value.set(next);
            if let Some(f) = cb {
                f(next);
            }
        }
    }
}

impl Widget for Stepper {
    fn natural_size(&self) -> Size {
        let w = if self.rect.w() > 0.0 { self.rect.w() } else { STEPPER_W };
        let h = if self.rect.h() > 0.0 { self.rect.h() } else { size::em(STEPPER_H) };
        Size::new(w, h)
    }

    fn framed(mut self, r: Rect) -> Self {
        self.rect = r;
        self
    }

    fn baseline(&self, s: Size) -> Option<f32> {
        let st = TextStyle { family: font::MONO.into(), size: type_size::SM, weight: Weight::Regular, color: Color::TRANSPARENT };
        Some(crate::text::baseline(s.h, &st))
    }
}

impl View for Stepper {
    #[cfg_attr(debug_assertions, track_caller)]
    fn render(&self, ctx: &mut Ctx) {
        ctx.widget_site();
        let t = ctx.theme;
        let w = if self.rect.w() > 0.0 { self.rect.w() } else { STEPPER_W };
        let h = if self.rect.h() > 0.0 { self.rect.h() } else { size::em(STEPPER_H) };
        let r = Rect::new(self.rect.x(), self.rect.y(), w, h);

        let is_editing = self.enabled && self.editable.as_ref().is_some_and(|(_, ed)| ed.get());
        if is_editing {
            if let Some((edit, editing)) = &self.editable {
                let val = self.value.clone();
                let ed_submit = editing.clone();
                let ed_esc = editing.clone();
                let cb = self.on_change.clone();
                let (min, max, prec) = (self.min, self.max, self.precision);
                let mut tf = TextField::new(edit.clone())
                    .autofocus(true)
                    .at(r.x(), r.y())
                    .width(r.w())
                    .on_submit(move |raw| {
                        let cleaned = raw.trim().trim_end_matches(|c: char| !c.is_ascii_digit() && c != '.' && c != '-');
                        if let Ok(parsed) = cleaned.trim().parse::<f64>() {
                            if parsed.is_finite() {
                                let next = clamp_and_clean(parsed, min, max, prec);
                                val.set(next);
                                if let Some(f) = &cb {
                                    f(next);
                                }
                            }
                        }
                        ed_submit.set(false);
                    })
                    .on_escape(move || ed_esc.set(false));
                tf.rect.size.h = r.h();
                tf.render(ctx);
                return;
            }
        }

        let halo = ctx.add(Node::Rect { rect: inflate(r, 3.0), fill: Color::TRANSPARENT, radius: radius::XS + 3.0 });
        let ring = ctx.add(Node::Rect { rect: inflate(r, 1.0), fill: Color::TRANSPARENT, radius: radius::XS + 1.0 });
        let edge_col = if self.enabled { t.border_strong() } else { t.border_default() };
        let outer = ctx.add(Node::Rect { rect: r, fill: edge_col, radius: radius::XS });
        let inner_r = inflate(r, -stroke::DEFAULT);
        let fill_col = if self.enabled { t.bg_elevated() } else { t.bg_surface() };
        ctx.tree.insert(Some(outer), Node::Rect { rect: inner_r, fill: fill_col, radius: (radius::XS - stroke::DEFAULT).max(0.0) });

        let btn_w = STEP_BTN_W.min((inner_r.w() * 0.28).max(14.0));
        let minus_r = Rect::new(inner_r.x(), inner_r.y(), btn_w, inner_r.h());
        let plus_r = Rect::new(inner_r.x() + inner_r.w() - btn_w, inner_r.y(), btn_w, inner_r.h());
        let val_r = Rect::new(minus_r.x() + minus_r.w(), inner_r.y(), (inner_r.w() - 2.0 * btn_w).max(1.0), inner_r.h());

        let raw_cur = self.value.get();
        let cur = if raw_cur.is_finite() { raw_cur.clamp(self.min, self.max) } else { self.min };
        let can_dec = self.enabled && cur > self.min + 1e-9;
        let can_inc = self.enabled && cur < self.max - 1e-9;

        let minus_hit = ctx.tree.insert(Some(outer), Node::Rect { rect: minus_r, fill: Color::TRANSPARENT, radius: (radius::XS - stroke::DEFAULT).max(0.0) });
        let val_hit = ctx.tree.insert(Some(outer), Node::Rect { rect: val_r, fill: Color::TRANSPARENT, radius: 0.0 });
        let plus_hit = ctx.tree.insert(Some(outer), Node::Rect { rect: plus_r, fill: Color::TRANSPARENT, radius: (radius::XS - stroke::DEFAULT).max(0.0) });

        let m_fill = if !can_dec {
            Color::TRANSPARENT
        } else if ctx.is_pressed(minus_hit) {
            t.state_pressed()
        } else if ctx.is_hovered(minus_hit) {
            t.state_hover()
        } else {
            Color::TRANSPARENT
        };
        let p_fill = if !can_inc {
            Color::TRANSPARENT
        } else if ctx.is_pressed(plus_hit) {
            t.state_pressed()
        } else if ctx.is_hovered(plus_hit) {
            t.state_hover()
        } else {
            Color::TRANSPARENT
        };
        if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(minus_hit) {
            *fill = m_fill;
        }
        if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(plus_hit) {
            *fill = p_fill;
        }

        // Subtle vertical seams flanking the numeric readout.
        ctx.tree.insert(Some(outer), Node::Rect {
            rect: Rect::new(minus_r.x() + minus_r.w(), inner_r.y() + 3.0, stroke::DEFAULT, (inner_r.h() - 6.0).max(1.0)),
            fill: t.border_default(),
            radius: 0.0,
        });
        ctx.tree.insert(Some(outer), Node::Rect {
            rect: Rect::new(plus_r.x() - stroke::DEFAULT, inner_r.y() + 3.0, stroke::DEFAULT, (inner_r.h() - 6.0).max(1.0)),
            fill: t.border_default(),
            radius: 0.0,
        });

        // Minus and plus Phosphor glyphs pinned at 14 pt.
        let icon_st = |c: Color| TextStyle { family: font::ICONS.into(), size: 14.0, weight: Weight::Regular, color: c };
        let m_col = if can_dec { t.text_secondary() } else { t.text_disabled() };
        let m_sz = Node::measure_text(&phosphor::MINUS.to_string(), &icon_st(m_col));
        ctx.tree.insert(Some(minus_hit), Node::Text {
            rect: Rect::new(minus_r.x() + (minus_r.w() - m_sz.w) / 2.0, minus_r.y() + (minus_r.h() - m_sz.h) / 2.0, m_sz.w, m_sz.h),
            content: phosphor::MINUS.to_string(),
            style: icon_st(m_col),
        });
        let p_col = if can_inc { t.text_secondary() } else { t.text_disabled() };
        let p_sz = Node::measure_text(&phosphor::PLUS.to_string(), &icon_st(p_col));
        ctx.tree.insert(Some(plus_hit), Node::Text {
            rect: Rect::new(plus_r.x() + (plus_r.w() - p_sz.w) / 2.0, plus_r.y() + (plus_r.h() - p_sz.h) / 2.0, p_sz.w, p_sz.h),
            content: phosphor::PLUS.to_string(),
            style: icon_st(p_col),
        });

        // Center value readout in IBM Plex Mono 13 pt.
        let text_col = if self.enabled { t.text_primary() } else { t.text_disabled() };
        let label = format_value(cur, self.precision, &self.suffix);
        let val_st = TextStyle { family: font::MONO.into(), size: type_size::SM, weight: Weight::Regular, color: text_col };
        let val_sz = Node::measure_text(&label, &val_st);
        ctx.tree.insert(Some(val_hit), Node::Text {
            rect: Rect::new(val_r.x() + (val_r.w() - val_sz.w) / 2.0, val_r.y() + (val_r.h() - val_sz.h) / 2.0, val_sz.w, val_sz.h),
            content: label,
            style: val_st,
        });

        if self.enabled && ctx.is_focus_visible(outer) {
            if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(halo) {
                *fill = t.accent_bg();
            }
            if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(ring) {
                *fill = t.focus_ring();
            }
        }

        if self.enabled {
            let (min, max, step, prec) = (self.min, self.max, self.step, self.precision);
            if can_dec {
                let v = self.value.clone();
                let cb = self.on_change.clone();
                ctx.on_click(minus_hit, move || Self::apply_step(&v, -step, min, max, prec, &cb));
            }
            if can_inc {
                let v = self.value.clone();
                let cb = self.on_change.clone();
                ctx.on_click(plus_hit, move || Self::apply_step(&v, step, min, max, prec, &cb));
            }
            if let Some((edit, editing)) = &self.editable {
                let edit = edit.clone();
                let editing = editing.clone();
                let v = self.value.clone();
                ctx.on_click(val_hit, move || {
                    let raw = v.get();
                    let safe = if raw.is_finite() { raw.clamp(min, max) } else { min };
                    let s = format_value(safe, prec, "");
                    edit.set(TextEdit::new(&s));
                    editing.set(true);
                });
            }

            // Focusable outer container handles arrow keys, Home/End, and wheel scrolling.
            ctx.focusable(outer);
            let v_key = self.value.clone();
            let cb_key = self.on_change.clone();
            ctx.on_key(outer, move |ev| {
                let Event::Key { kind, key, modifiers, .. } = ev else { return };
                if !kind.pressed() {
                    return;
                }
                let mult = if modifiers.shift { 10.0 } else { 1.0 };
                match key {
                    Key::Up | Key::Right => Self::apply_step(&v_key, step * mult, min, max, prec, &cb_key),
                    Key::Down | Key::Left => Self::apply_step(&v_key, -step * mult, min, max, prec, &cb_key),
                    Key::Home => {
                        let cur = v_key.get();
                        if (cur - min).abs() > 1e-9 {
                            v_key.set(min);
                            if let Some(f) = &cb_key {
                                f(min);
                            }
                        }
                    }
                    Key::End => {
                        let cur = v_key.get();
                        if (cur - max).abs() > 1e-9 {
                            v_key.set(max);
                            if let Some(f) = &cb_key {
                                f(max);
                            }
                        }
                    }
                    _ => {}
                }
            });

            let v_wheel = self.value.clone();
            let cb_wheel = self.on_change.clone();
            ctx.on_scroll(outer, move |input| {
                let ScrollKind::Wheel { dy, .. } = input.kind else { return };
                if dy.abs() < 1.0 {
                    return;
                }
                // Wheel up (negative dy) increments; wheel down (positive dy) decrements.
                let dir = if dy < 0.0 { 1.0 } else { -1.0 };
                Self::apply_step(&v_wheel, dir * step, min, max, prec, &cb_wheel);
            });
        }

        if let Some(tip) = &self.tooltip {
            ctx.tooltip(outer, tip.clone());
            ctx.tooltip(minus_hit, tip.clone());
            ctx.tooltip(val_hit, tip.clone());
            ctx.tooltip(plus_hit, tip.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::event::{KeyEventKind, Modifiers, ScrollPhase};
    use crate::geom::Point;
    use std::cell::Cell;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    fn click(app: &mut App<impl View>, x: f32, y: f32) {
        app.handle_event(Event::PointerDown { at: Point::new(x, y) });
        app.handle_event(Event::PointerUp { at: Point::new(x, y) });
        app.tick();
    }

    #[test]
    fn stepper_clicks_clamps_keys_and_wheel() {
        let dirty = Arc::new(AtomicBool::new(true));
        let val = Mutable::with_dirty(11.0, dirty.clone());
        let seen = Rc::new(Cell::new(11.0));

        struct Harness(Mutable<f64>, Rc<Cell<f64>>);
        impl View for Harness {
            fn render(&self, ctx: &mut Ctx) {
                let s = self.1.clone();
                Stepper::new(self.0.clone(), 8.0, 14.0, 1.0)
                    .suffix("pt")
                    .compact()
                    .at(10.0, 10.0)
                    .width(84.0)
                    .on_change(move |v| s.set(v))
                    .render(ctx);
            }
        }

        let mut app = App::new_with_flag(Harness(val.clone(), seen.clone()), dirty);
        app.tick();

        // Click '+' on the right (x = 84, y = 22).
        click(&mut app, 84.0, 22.0);
        assert_eq!(val.get(), 12.0);
        assert_eq!(seen.get(), 12.0);

        // Click '+' three more times: must clamp at 14.0.
        for _ in 0..3 {
            click(&mut app, 84.0, 22.0);
        }
        assert_eq!(val.get(), 14.0);

        // Click '−' on the left (x = 20, y = 22).
        click(&mut app, 20.0, 22.0);
        assert_eq!(val.get(), 13.0);

        // Tab focuses outer stepper; Down decrements, Home jumps to min (8.0), End to max (14.0).
        app.handle_event(Event::Key { kind: KeyEventKind::Down, key: Key::Tab, modifiers: Modifiers::default(), chars: String::new() });
        app.handle_event(Event::Key { kind: KeyEventKind::Down, key: Key::Down, modifiers: Modifiers::default(), chars: String::new() });
        app.tick();
        assert_eq!(val.get(), 12.0);

        app.handle_event(Event::Key { kind: KeyEventKind::Down, key: Key::Home, modifiers: Modifiers::default(), chars: String::new() });
        app.tick();
        assert_eq!(val.get(), 8.0);

        // Wheel up increments from 8.0 to 9.0.
        app.handle_event(Event::Scroll {
            at: Some(Point::new(50.0, 22.0)),
            dx: 0.0,
            dy: -12.0,
            modifiers: Modifiers::default(),
            phase: ScrollPhase::None,
        });
        app.tick();
        assert_eq!(val.get(), 9.0);
    }

    #[test]
    fn stepper_editable_entry_autofocuses_commits_and_escapes() {
        let dirty = Arc::new(AtomicBool::new(true));
        let val = Mutable::with_dirty(12.0, dirty.clone());
        let edit = Mutable::with_dirty(TextEdit::default(), dirty.clone());
        let editing = Mutable::with_dirty(false, dirty.clone());

        struct Harness(Mutable<f64>, Mutable<TextEdit>, Mutable<bool>);
        impl View for Harness {
            fn render(&self, ctx: &mut Ctx) {
                Stepper::new(self.0.clone(), 6.0, 72.0, 1.0)
                    .editable(self.1.clone(), self.2.clone())
                    .at(10.0, 10.0)
                    .width(84.0)
                    .render(ctx);
            }
        }

        let mut app = App::new_with_flag(Harness(val.clone(), edit.clone(), editing.clone()), dirty);
        app.tick();

        // Single click on center readout enters edit mode AND autofocuses immediately (no second click needed).
        click(&mut app, 52.0, 24.0);
        assert!(editing.get());
        app.tick();

        // Type "9" after "12" ("129") and press Enter -> clamps to 72.0 and exits edit mode.
        app.handle_event(Event::Key { kind: KeyEventKind::Down, key: Key::Char, modifiers: Modifiers::default(), chars: "9".into() });
        app.tick();
        app.handle_event(Event::Key { kind: KeyEventKind::Down, key: Key::Enter, modifiers: Modifiers::default(), chars: String::new() });
        app.tick();
        assert!(!editing.get());
        assert_eq!(val.get(), 72.0);

        // Click again, type "0", press Escape -> cancels edit without mutating val.
        click(&mut app, 52.0, 24.0);
        assert!(editing.get());
        app.tick();
        app.handle_event(Event::Key { kind: KeyEventKind::Down, key: Key::Char, modifiers: Modifiers::default(), chars: "0".into() });
        app.tick();
        app.handle_event(Event::Key { kind: KeyEventKind::Down, key: Key::Escape, modifiers: Modifiers::default(), chars: String::new() });
        app.tick();
        assert!(!editing.get(), "Escape must cancel inline editing");
        assert_eq!(val.get(), 72.0, "Escape must not change committed value");
    }

    #[test]
    fn stepper_recovers_cleanly_from_nan_value() {
        let dirty = Arc::new(AtomicBool::new(true));
        let val = Mutable::with_dirty(f64::NAN, dirty.clone());
        struct Harness(Mutable<f64>);
        impl View for Harness {
            fn render(&self, ctx: &mut Ctx) {
                Stepper::new(self.0.clone(), 8.0, 24.0, 2.0).at(10.0, 10.0).width(84.0).render(ctx);
            }
        }
        let mut app = App::new_with_flag(Harness(val.clone()), dirty);
        app.tick();
        // Clicking '+' steps cleanly from min (8.0) -> 10.0 rather than wedging on NaN.
        click(&mut app, 84.0, 24.0);
        assert_eq!(val.get(), 10.0);
    }
}
