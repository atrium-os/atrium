//! Calculator's window, headless: keys and buttons, the display, the
//! history and the modes.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use atrium_calc::ui::CalcView;
use pergola::event::{Event, Key, KeyEventKind, Modifiers};
use pergola::geom::Point;
use pergola::node::Node;
use pergola::App;

struct Rig {
    view: CalcView,
    app: App<CalcView>,
}

impl Rig {
    fn new(w: f32, h: f32) -> Rig {
        let dirty = Arc::new(AtomicBool::new(true));
        let view = CalcView::new((w, h), dirty.clone());
        let mut app = App::new_with_flag(view.clone(), dirty);
        app.tick();
        Rig { view, app }
    }

    fn frame(&mut self) {
        self.view.settle();
        self.app.tick();
    }

    fn key(&mut self, key: Key, chars: &str, modifiers: Modifiers) {
        let ev = Event::Key { kind: KeyEventKind::Down, key, modifiers, chars: chars.into() };
        if !self.view.key(&ev) {
            self.app.handle_event(ev);
        }
        self.frame();
    }

    fn typed(&mut self, s: &str) {
        for c in s.chars() {
            self.key(Key::Char, &c.to_string(), Modifiers::default());
        }
    }

    fn texts(&self) -> Vec<(String, pergola::geom::Rect)> {
        self.app.tree().iter().filter_map(|(_, n)| match n {
            Node::Text { rect, content, .. } => Some((content.clone(), *rect)),
            _ => None,
        }).collect()
    }

    fn has(&self, s: &str) -> bool {
        self.texts().iter().any(|(t, _)| t == s)
    }

    /// Clicks the button showing `label` (the last one drawn, if several).
    fn click(&mut self, label: &str) {
        let r = self.texts().into_iter().filter(|(t, _)| t == label).map(|(_, r)| r).last()
            .unwrap_or_else(|| panic!("no {label:?} on screen: {:?}", self.texts().iter().map(|t| &t.0).collect::<Vec<_>>()));
        let at = Point::new(r.x() + r.w() / 2.0, r.y() + r.h() / 2.0);
        self.app.handle_event(Event::PointerDown { at });
        self.app.handle_event(Event::PointerUp { at });
        self.frame();
    }

    fn answer(&self) -> String {
        self.view.session.get_cloned().shown.clone().unwrap_or_else(|e| format!("error: {e}"))
    }
}

fn ctrl() -> Modifiers {
    Modifiers { ctrl: true, ..Modifiers::default() }
}

#[test]
fn typing_a_sum_and_enter() {
    let mut r = Rig::new(720.0, 520.0);
    r.typed("12+30");
    assert!(r.has("12+30"));
    assert!(r.has("= 42"), "a preview while typing");
    r.key(Key::Enter, "", Modifiers::default());
    assert_eq!(r.answer(), "42");
    assert!(r.has("42"));
    assert!(r.has("12+30 = 42"), "the sum is in the history");
    r.key(Key::Escape, "", Modifiers::default());
    assert_eq!(r.view.session.get_cloned().input, "");
}

#[test]
fn pressing_the_keypad() {
    let mut r = Rig::new(720.0, 520.0);
    for k in ["7", "×", "6", "="] {
        r.click(k);
    }
    assert_eq!(r.answer(), "42");
    for k in ["1", "÷", "0", "="] {
        r.click(k);
    }
    assert!(r.has("Can't divide by zero"));
    r.click(&pergola::widgets::phosphor::BACKSPACE.to_string());
    r.click("4");
    r.click("=");
    assert_eq!(r.answer(), "0.25");
}

#[test]
fn history_puts_a_sum_back_and_clears() {
    let mut r = Rig::new(720.0, 520.0);
    r.typed("2^10");
    r.key(Key::Enter, "", Modifiers::default());
    r.typed("5");
    r.click("2^10 = 1024");
    assert_eq!(r.view.session.get_cloned().input, "2^10");
    assert!(r.has("No sums yet") == false);
    r.view.act(atrium_calc::ui::Action::ClearHistory);
    r.frame();
    assert!(r.has("No sums yet"));
}

#[test]
fn scientific_keys() {
    let mut r = Rig::new(720.0, 520.0);
    r.key(Key::Char, "2", ctrl());
    assert!(r.has("sin"));
    assert!(r.has("Angles in degrees"));
    for k in ["sin", "3", "0", ")", "="] {
        r.click(k);
    }
    assert_eq!(r.answer(), "0.5");
    r.click("Rad");
    assert!(r.has("Angles in radians"));
    for k in ["C", "cos", "π", ")", "="] {
        r.click(k);
    }
    assert_eq!(r.answer(), "-1");
}

#[test]
fn programmer_keys_follow_the_base() {
    let mut r = Rig::new(720.0, 520.0);
    r.key(Key::Char, "3", ctrl());
    assert!(r.has("64-bit signed, DEC"));
    // A is not a decimal digit: its key does nothing until HEX.
    r.click("A");
    assert_eq!(r.view.session.get_cloned().input, "");
    r.click("HEX");
    for k in ["A", "AND", "F", "="] {
        r.click(k);
    }
    assert_eq!(r.answer(), "A");
    assert!(r.has("10"), "the decimal row");
    assert!(r.has("1010"), "the binary row");
    r.click("8");
    assert!(r.has("8-bit signed, HEX"));
    r.click("Signed");
    assert!(r.has("8-bit unsigned, HEX"));
    // The keyboard types what the mode takes.
    r.typed("ff+1");
    r.key(Key::Enter, "", Modifiers::default());
    assert_eq!(r.answer(), "0");
    // Back to Basic, the programmer sum is gone.
    r.key(Key::Char, "1", ctrl());
    assert_eq!(r.view.session.get_cloned().input, "");
    assert!(!r.has("AND"));
}

#[test]
fn a_narrow_window_has_no_history_pane() {
    let mut r = Rig::new(420.0, 520.0);
    r.typed("1+1");
    r.key(Key::Enter, "", Modifiers::default());
    assert!(!r.has("History"));
    assert!(!r.has("1+1 = 2"));
    let mut wide = Rig::new(720.0, 520.0);
    wide.frame();
    assert!(wide.has("History"));
    assert!(wide.has("No sums yet"));
}

#[test]
fn text_is_bounded_on_screen() {
    // A sum longer than the display shows its end, within the window.
    let mut r = Rig::new(720.0, 520.0);
    r.typed(&"1+".repeat(200));
    for (_, rect) in r.texts() {
        assert!(rect.x() >= -0.5 && rect.x() + rect.w() <= 720.5, "{rect:?}");
    }
}
