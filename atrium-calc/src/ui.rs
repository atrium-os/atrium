//! Calculator's window (calculator.md §4): the sum and its answer, the
//! keypad for the mode, and the history. It holds one [`Session`]; the
//! binary only opens the window and steps it, so all of this runs headless
//! in the tests.

use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use atrium_chrome::{
    truncate_to_width, AppMark, CapsuleTab, CommandPalette, CommandPaletteState, HeaderBar,
    PaletteEntry, StatusBar, HEADER_BAR_H, STATUS_BAR_H,
};
use pergola::event::{Event, Key};
use pergola::geom::Rect;
use pergola::node::Node;
use pergola::reactive::Mutable;
use pergola::theme::{font, space, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{phosphor, Button};
use pergola::TextStyle;

use crate::engine::Angle;
use crate::prog::{self, Base, Word, WIDTHS};
use crate::session::{Mode, Press, Session};

/// Everything the window can be asked to do, by a key, a button or the
/// command palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Press(Press),
    Mode(Mode),
    Angle(Angle),
    Base(Base),
    Width(u32),
    Signed(bool),
    Recall(usize),
    ClearHistory,
}

/// The history pane's width, shown when the window is at least
/// [`HISTORY_MIN_WINDOW`] wide.
pub const HISTORY_W: f32 = 240.0;
pub const HISTORY_MIN_WINDOW: f32 = 600.0;
/// The display's height above the keypad (more in programmer mode, for
/// the four bases).
const DISPLAY_H: f32 = 112.0;

#[derive(Clone)]
pub struct CalcView {
    pub session: Mutable<Session>,
    pub size: Mutable<(f32, f32)>,
    pub mode_tab: Mutable<usize>,
    pub palette: CommandPaletteState,
    pub palette_entries: Rc<Vec<PaletteEntry<Action>>>,
    pub actions: Arc<Mutex<Vec<Action>>>,
    pub dirty: Arc<AtomicBool>,
}

fn palette_entries() -> Vec<PaletteEntry<Action>> {
    let mut v = vec![
        PaletteEntry::new("Basic", Action::Mode(Mode::Basic)).category("Mode").shortcut("Ctrl+1"),
        PaletteEntry::new("Scientific", Action::Mode(Mode::Scientific)).category("Mode").shortcut("Ctrl+2"),
        PaletteEntry::new("Programmer", Action::Mode(Mode::Programmer)).category("Mode").shortcut("Ctrl+3"),
        PaletteEntry::new("Clear", Action::Press(Press::Clear)).category("Edit").shortcut("Esc"),
        PaletteEntry::new("Clear History", Action::ClearHistory).category("Edit"),
        PaletteEntry::new("Angles in Degrees", Action::Angle(Angle::Degrees)).category("Scientific"),
        PaletteEntry::new("Angles in Radians", Action::Angle(Angle::Radians)).category("Scientific"),
        PaletteEntry::new("Hexadecimal", Action::Base(Base::Hex)).category("Programmer"),
        PaletteEntry::new("Decimal", Action::Base(Base::Dec)).category("Programmer"),
        PaletteEntry::new("Octal", Action::Base(Base::Oct)).category("Programmer"),
        PaletteEntry::new("Binary", Action::Base(Base::Bin)).category("Programmer"),
        PaletteEntry::new("Signed", Action::Signed(true)).category("Programmer"),
        PaletteEntry::new("Unsigned", Action::Signed(false)).category("Programmer"),
    ];
    for b in WIDTHS {
        v.push(PaletteEntry::new(format!("{b}-bit Word"), Action::Width(b)).category("Programmer"));
    }
    v
}

/// One key: what it shows, what it types, and whether it is the one
/// accent button (`=`).
#[derive(Clone)]
struct KeyCap {
    label: &'static str,
    press: Press,
    tooltip: &'static str,
}

fn t(label: &'static str, text: &'static str) -> Option<KeyCap> {
    Some(KeyCap { label, press: Press::Text(text.into()), tooltip: "" })
}

fn k(label: &'static str, press: Press, tooltip: &'static str) -> Option<KeyCap> {
    Some(KeyCap { label, press, tooltip })
}

/// The basic block, the same in every mode but for the operators'
/// spelling in programmer mode.
fn basic_keys(prog: bool) -> Vec<[Option<KeyCap>; 4]> {
    let (div, mul, sub, pct) = if prog { ("/", "*", "-", "%") } else { ("÷", "×", "−", "%") };
    vec![
        [k("C", Press::Clear, "Clear  Esc"), k("Back", Press::Back, "Back  Backspace"), if prog { t("mod", "%") } else { t(pct, "%") }, t(div, div)],
        [t("7", "7"), t("8", "8"), t("9", "9"), t(mul, mul)],
        [t("4", "4"), t("5", "5"), t("6", "6"), t(sub, sub)],
        [t("1", "1"), t("2", "2"), t("3", "3"), t("+", "+")],
        [k("±", Press::Negate, "Change sign"), t("0", "0"), if prog { None } else { t(".", ".") }, k("=", Press::Equals, "Work out  Enter")],
    ]
}

fn extra_keys(mode: Mode) -> Vec<[Option<KeyCap>; 4]> {
    match mode {
        Mode::Basic => Vec::new(),
        Mode::Scientific => vec![
            [t("(", "("), t(")", ")"), t("x²", "^2"), t("xʸ", "^")],
            [t("sin", "sin("), t("cos", "cos("), t("tan", "tan("), t("√", "√(")],
            [t("asin", "asin("), t("acos", "acos("), t("atan", "atan("), t("∛", "∛(")],
            [t("ln", "ln("), t("log", "log("), t("e", "e"), t("π", "π")],
            [t("x!", "!"), t("mod", " mod "), t("ans", "ans"), t("EE", "e")],
        ],
        Mode::Programmer => vec![
            [t("A", "A"), t("B", "B"), t("AND", "&"), t("OR", "|")],
            [t("C", "C"), t("D", "D"), t("XOR", "^"), t("NOT", "~")],
            [t("E", "E"), t("F", "F"), t("<<", "<<"), t(">>", ">>")],
            [t("(", "("), t(")", ")"), None, None],
            [None, None, None, None],
        ],
    }
}

/// Whether a programmer key's digit is one of `base`'s.
fn digit_ok(label: &str, base: Base) -> bool {
    let mut c = label.chars();
    match (c.next(), c.next()) {
        (Some(d), None) if d.is_ascii_hexdigit() => d.to_digit(16).is_some_and(|v| v < base.radix()),
        _ => true,
    }
}

impl CalcView {
    pub fn new(size: (f32, f32), dirty: Arc<AtomicBool>) -> CalcView {
        CalcView {
            session: Mutable::with_dirty(Session::default(), dirty.clone()),
            size: Mutable::with_dirty(size, dirty.clone()),
            mode_tab: Mutable::with_dirty(0, dirty.clone()),
            palette: CommandPaletteState::with_dirty(dirty.clone()),
            palette_entries: Rc::new(palette_entries()),
            actions: Arc::new(Mutex::new(Vec::new())),
            dirty,
        }
    }

    fn sender(&self) -> Arc<dyn Fn(Action) + Send + Sync> {
        let q = self.actions.clone();
        let d = self.dirty.clone();
        Arc::new(move |a| {
            if let Ok(mut q) = q.lock() {
                q.push(a);
            }
            d.store(true, Ordering::Release);
        })
    }

    pub fn take_actions(&self) -> Vec<Action> {
        self.actions.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default()
    }

    /// Does what was asked, then forgets it.
    pub fn settle(&self) {
        for a in self.take_actions() {
            self.act(a);
        }
    }

    pub fn act(&self, a: Action) {
        let mut s = self.session.get_cloned();
        match a {
            Action::Press(p) => s.press(p),
            Action::Mode(m) => {
                s.set_mode(m);
                self.mode_tab.set(Mode::ALL.iter().position(|x| *x == m).unwrap_or(0));
            }
            Action::Angle(an) => s.set_angle(an),
            Action::Base(b) => s.set_base(b),
            Action::Width(bits) => {
                if let Some(w) = Word::new(bits, s.word.signed) {
                    s.set_word(w);
                }
            }
            Action::Signed(signed) => {
                if let Some(w) = Word::new(s.word.bits, signed) {
                    s.set_word(w);
                }
            }
            Action::Recall(i) => {
                let was = s.mode;
                s.recall(i);
                if s.mode != was {
                    self.mode_tab.set(Mode::ALL.iter().position(|x| *x == s.mode).unwrap_or(0));
                }
            }
            Action::ClearHistory => s.clear_history(),
        }
        self.session.set(s);
    }

    /// Keys before the app's own dispatch: the palette first, then typing.
    pub fn key(&self, ev: &Event) -> bool {
        if atrium_chrome::palette_trigger_hit(ev) {
            self.palette.toggle();
            return true;
        }
        if self.palette.is_open() {
            if let Some(chosen) = self.palette.handle_key(ev, &self.palette_entries) {
                if let Some(a) = chosen {
                    (self.sender())(a);
                }
                return true;
            }
            return false;
        }
        match key_action(ev, self.session.get_cloned().mode) {
            Some(a) => {
                (self.sender())(a);
                true
            }
            None => false,
        }
    }
}

/// What a key typed on the keyboard does in `mode`.
pub fn key_action(ev: &Event, mode: Mode) -> Option<Action> {
    let Event::Key { kind, key, modifiers: m, chars } = ev else { return None };
    if !kind.pressed() {
        return None;
    }
    let primary = m.ctrl || m.meta;
    match key {
        Key::Enter => Some(Action::Press(Press::Equals)),
        Key::Backspace => Some(Action::Press(Press::Back)),
        Key::Escape | Key::Delete => Some(Action::Press(Press::Clear)),
        Key::Char if primary && !m.alt => match chars.as_str() {
            "1" => Some(Action::Mode(Mode::Basic)),
            "2" => Some(Action::Mode(Mode::Scientific)),
            "3" => Some(Action::Mode(Mode::Programmer)),
            _ => None,
        },
        Key::Char if !primary && !m.alt => {
            let c = chars.chars().next()?;
            if chars.chars().count() != 1 {
                return None;
            }
            if c == '=' {
                return Some(Action::Press(Press::Equals));
            }
            let ok = match mode {
                Mode::Programmer => c.is_ascii_alphanumeric() || "+-*/%&|^~()<>_ ".contains(c),
                _ => c.is_ascii_alphanumeric() || "+-*/^!%(). ×÷−π√∛".contains(c),
            };
            ok.then(|| Action::Press(Press::Text(c.to_string())))
        }
        _ => None,
    }
}

fn text_at(ctx: &mut Ctx, key: u64, words: &str, style: TextStyle, x_right: f32, y: f32, max_w: f32) {
    // The sum is cut from the left: its end is what was just typed.
    let shown = if Node::measure_text(words, &style).w <= max_w {
        words.to_string()
    } else {
        let rev: String = words.chars().rev().collect();
        let cut = truncate_to_width(&rev, &style, max_w);
        cut.chars().rev().collect()
    };
    let m = Node::measure_text(&shown, &style);
    ctx.key(key);
    ctx.add(Node::Text { rect: Rect::new(x_right - m.w.min(max_w), y, m.w.min(max_w), m.h), content: shown, style });
}

impl View for CalcView {
    fn render(&self, ctx: &mut Ctx) {
        let (w, h) = self.size.get();
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let s = self.session.get_cloned();
        let send = self.sender();
        let theme = ctx.theme;

        // The body is a content area: canvas, never the window tone (deep teal on light).
        ctx.add(Node::Rect { rect: Rect::new(0.0, 0.0, w, h), fill: theme.bg_canvas(), radius: 0.0 });

        let history = w >= HISTORY_MIN_WINDOW;
        let pad_w = if history { w - HISTORY_W } else { w };
        let top = HEADER_BAR_H;
        let bottom = (h - STATUS_BAR_H).max(top);
        let inner = pad_w - 2.0 * space::LG;

        // The display: the sum (or a preview of its answer) and the answer.
        let sec = TextStyle { family: font::MONO.into(), size: type_size::MD, weight: Weight::Regular, color: theme.text_secondary() };
        let x_right = pad_w - space::LG;
        text_at(ctx, 9001, &s.input, sec.clone(), x_right, top + space::MD, inner);
        let (big, colour) = match &s.shown {
            Ok(r) => (s.preview().map(|p| format!("= {p}")).unwrap_or_else(|| r.clone()), theme.text_primary()),
            Err(e) => (e.clone(), theme.danger_fg()),
        };
        let size = if s.shown.is_ok() { type_size::XXXL } else { type_size::LG };
        let big_style = TextStyle { family: font::MONO.into(), size, weight: Weight::Regular, color: colour };
        text_at(ctx, 9002, &big, big_style, x_right, top + space::MD + 28.0, inner);

        let mut y = top + DISPLAY_H;
        if s.mode == Mode::Programmer {
            // The answer in all four bases; pressing one reads in it.
            let v = s.prog_ans;
            for (i, b) in [Base::Hex, Base::Dec, Base::Oct, Base::Bin].into_iter().enumerate() {
                let sb = send.clone();
                Button::ghost(b.name()).at(space::LG, y).width(48.0).height(20.0).active(s.base == b)
                    .tooltip(format!("Read numbers in {}", b.name())).on_click(move || sb(Action::Base(b))).render(ctx);
                let st = TextStyle { family: font::MONO.into(), size: type_size::SM, weight: Weight::Regular, color: theme.text_secondary() };
                text_at(ctx, 9100 + i as u64, &prog::show(v, s.word, b), st, x_right, y + 2.0, inner - 56.0);
                y += 22.0;
            }
            y += 8.0;
        }

        // The keypad: the mode's own keys to the left of the basic block.
        let extra = extra_keys(s.mode);
        let basic = basic_keys(s.mode == Mode::Programmer);
        let cols = if extra.is_empty() { 4 } else { 8 };
        let gap = space::XS;
        let kw = ((inner - gap * (cols as f32 - 1.0)) / cols as f32).max(1.0);
        let rows = basic.len();
        let kh = ((bottom - space::LG - y - gap * (rows as f32 - 1.0)) / rows as f32).clamp(1.0, 64.0);
        for r in 0..rows {
            let row: Vec<Option<KeyCap>> = extra.get(r).cloned().into_iter().flatten().chain(basic[r].iter().cloned()).collect();
            for (c, cap) in row.into_iter().enumerate() {
                let Some(cap) = cap else { continue };
                let x = space::LG + c as f32 * (kw + gap);
                let ky = y + r as f32 * (kh + gap);
                let enabled = s.mode != Mode::Programmer || !matches!(cap.press, Press::Text(_)) || digit_ok(cap.label, s.base);
                let sb = send.clone();
                let p = cap.press.clone();
                let b = match (&cap.press, cap.label) {
                    (Press::Equals, _) => Button::primary(cap.label),
                    // IBM Plex has no ⌫; the icon font has it.
                    (Press::Back, _) => Button::ghost(cap.label).icon(phosphor::BACKSPACE),
                    (Press::Text(_), l) if l.len() == 1 && l.as_bytes()[0].is_ascii_digit() => Button::secondary(cap.label),
                    _ => Button::ghost(cap.label),
                };
                let b = if cap.tooltip.is_empty() { b } else { b.tooltip(cap.tooltip) };
                b.at(x, ky).width(kw).height(kh).enabled(enabled).on_click(move || sb(Action::Press(p.clone()))).render(ctx);
            }
        }

        // History, newest first; pressing one puts its sum back.
        if history {
            let hx = pad_w;
            ctx.add(Node::Rect { rect: Rect::new(hx, top, 1.0, bottom - top), fill: theme.border_default(), radius: 0.0 });
            let head = TextStyle { family: font::SANS.into(), size: type_size::SM, weight: Weight::Semibold, color: theme.text_secondary() };
            let m = Node::measure_text("History", &head);
            ctx.key(9200);
            ctx.add(Node::Text { rect: Rect::new(hx + space::MD, top + space::MD, m.w, m.h), content: "History".into(), style: head });
            let sc = send.clone();
            Button::ghost("Clear History").icon(phosphor::TRASH).icon_size(14.0).at(w - space::MD - 22.0, top + space::SM).width(22.0).height(22.0)
                .enabled(!s.history.is_empty()).on_click(move || sc(Action::ClearHistory)).render(ctx);
            let mut hy = top + space::MD + 28.0;
            if s.history.is_empty() {
                let st = TextStyle { family: font::SANS.into(), size: type_size::SM, weight: Weight::Regular, color: theme.text_tertiary() };
                let m = Node::measure_text("No sums yet", &st);
                ctx.key(9201);
                ctx.add(Node::Text { rect: Rect::new(hx + space::MD, hy, m.w, m.h), content: "No sums yet".into(), style: st });
            }
            let row_h = 44.0;
            for (i, e) in s.history.iter().enumerate().rev() {
                if hy + row_h > bottom {
                    break;
                }
                let sr = send.clone();
                let label = format!("{} = {}", e.input, e.result);
                Button::ghost(label.clone()).at(hx + space::XS, hy).width(HISTORY_W - 2.0 * space::XS).height(row_h - 4.0)
                    .tooltip(format!("Use {} again", e.input)).on_click(move || sr(Action::Recall(i))).render(ctx);
                hy += row_h;
            }
        }

        // Header: the mode.
        let tabs = Mode::ALL.iter().map(|m| CapsuleTab::new(m.name()).tooltip(format!("{} mode", m.name()))).collect();
        let st = send.clone();
        let pal = self.palette.clone();
        HeaderBar::new(w)
            .app_mark(AppMark::new(phosphor::MATH_OPERATIONS, "Calculator"))
            .capsule_tabs(self.mode_tab.clone(), tabs)
            .on_tab_change(move |i| st(Action::Mode(Mode::ALL.get(i).copied().unwrap_or_default())))
            .on_command_palette(move || pal.open())
            .render(ctx);

        // Status bar: the mode's settings.
        let words = match s.mode {
            Mode::Basic => "Exact arithmetic".to_string(),
            Mode::Scientific => match s.angle {
                Angle::Degrees => "Angles in degrees".into(),
                Angle::Radians => "Angles in radians".into(),
            },
            Mode::Programmer => format!("{}-bit {}, {}", s.word.bits, if s.word.signed { "signed" } else { "unsigned" }, s.base.name()),
        };
        let mode = s.mode;
        let (angle, word) = (s.angle, s.word);
        let sb = send.clone();
        StatusBar::new(Rect::new(0.0, bottom, w, STATUS_BAR_H))
            .left_slot(move |ctx, r| {
                let st = TextStyle { family: font::SANS.into(), size: type_size::XS, weight: Weight::Regular, color: ctx.theme.text_secondary() };
                let m = Node::measure_text(&words, &st);
                ctx.key(9300);
                ctx.add(Node::Text { rect: Rect::new(r.x(), r.y() + (r.h() - m.h) * 0.5, m.w.min(r.w()), m.h), content: words.clone(), style: st });
                let mut x = r.x() + m.w + space::MD;
                let by = r.y() + (r.h() - 20.0) * 0.5;
                match mode {
                    Mode::Scientific => {
                        for (label, a) in [("Deg", Angle::Degrees), ("Rad", Angle::Radians)] {
                            let s2 = sb.clone();
                            Button::ghost(label).at(x, by).width(40.0).height(20.0).active(angle == a)
                                .on_click(move || s2(Action::Angle(a))).render(ctx);
                            x += 42.0;
                        }
                    }
                    Mode::Programmer => {
                        for bits in WIDTHS {
                            let s2 = sb.clone();
                            Button::ghost(bits.to_string()).at(x, by).width(30.0).height(20.0).active(word.bits == bits)
                                .tooltip(format!("{bits}-bit word")).on_click(move || s2(Action::Width(bits))).render(ctx);
                            x += 32.0;
                        }
                        let s2 = sb.clone();
                        let signed = word.signed;
                        Button::ghost(if signed { "Signed" } else { "Unsigned" }).at(x + space::XS, by).width(72.0).height(20.0)
                            .tooltip("Whether the top bit is a sign").on_click(move || s2(Action::Signed(!signed))).render(ctx);
                    }
                    Mode::Basic => {}
                }
            })
            .render(ctx);

        let s_pal = send;
        CommandPalette::new(self.palette.clone(), &self.palette_entries, w, h, move |a| s_pal(a))
            .placeholder("Search Calculator commands…")
            .render(ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The body is a content area: drawn on canvas, so text and keys never
    /// sit on the window tone (deep teal on light), which the display run
    /// caught.
    #[test]
    fn the_body_sits_on_canvas_not_the_window_tone() {
        let dirty = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let v = CalcView::new((900.0, 600.0), dirty);
        let t = pergola::theme::Semantic::LIGHT;
        let (tree, _) = pergola::view::render(&v, t);
        let whole = |r: pergola::geom::Rect| r.x() <= 0.0 && r.y() <= 0.0 && r.w() >= 900.0 && r.h() >= 600.0;
        let fills: Vec<_> = tree.iter().filter_map(|(_, n)| match n {
            pergola::node::Node::Rect { rect, fill, .. } if whole(*rect) => Some(*fill),
            _ => None,
        }).collect();
        assert!(fills.contains(&t.bg_canvas()), "no whole-window canvas fill: {fills:?}");
        assert!(!fills.contains(&t.bg_window()), "the body is on the window tone: {fills:?}");
    }
}
