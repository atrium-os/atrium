//! Translates `fresco_client::Event`s into `pergola::Event`s.
//!
//! Lives in the toolkit so apps don't repeat the translation. The
//! translation is deliberately small — it covers what TextField +
//! Button need (pointer down/up + printable characters + Backspace +
//! Tab + Enter + Escape) and forwards everything else as `None`.
//! Larger key coverage (function keys, full unicode IME) layers in
//! when those features are added.

use crate::event::{Event, Key, KeyEventKind, Modifiers, ScrollPhase};
use crate::geom::Point;

thread_local! {
    static POINTER_MODS: std::cell::Cell<Modifiers> = const { std::cell::Cell::new(Modifiers { ctrl: false, shift: false, alt: false, meta: false }) };
}

/// The modifier keys held at the last pointer press or release (a
/// Ctrl+click on a link, say): pointer events don't carry them.
pub fn pointer_modifiers() -> Modifiers {
    POINTER_MODS.with(|m| m.get())
}

/// Sets what [`pointer_modifiers`] answers ([`translate`] does, and tests).
pub fn set_pointer_modifiers(m: Modifiers) {
    POINTER_MODS.with(|c| c.set(m));
}

/// Map a fresco-client event to Pergola's input model. Returns `None`
/// when the input is irrelevant to the toolkit (e.g. window-resize
/// events, which the App handles separately).
pub fn translate(ev: &fresco_client::Event) -> Option<Event> {
    match ev {
        fresco_client::Event::PointerButton { x, y, pressed, modifiers, .. } => {
            set_pointer_modifiers(decode_modifiers(*modifiers));
            let at = Point::new(*x, *y);
            Some(if *pressed {
                Event::PointerDown { at }
            } else {
                Event::PointerUp { at }
            })
        }
        fresco_client::Event::PointerMotion { x, y, .. } => {
            Some(Event::PointerMove { at: Point::new(*x, *y) })
        }
        fresco_client::Event::Key { hid_usage, pressed, modifiers, repeat, .. } => {
            let mods = decode_modifiers(*modifiers);
            let kind = match (*pressed, *repeat) {
                (true, true) => KeyEventKind::Repeat,
                (true, false) => KeyEventKind::Down,
                (false, _) => KeyEventKind::Up,
            };
            let (key, chars) = decode_key(*hid_usage, &mods);
            Some(Event::Key { kind, key, modifiers: mods, chars })
        }
        // A wheel or trackpad delta, at wherever the pointer last was
        // (the App knows; the event does not say).
        fresco_client::Event::PointerScroll { dx, dy, phase, .. } => {
            Some(Event::Scroll { at: None, dx: *dx, dy: *dy, modifiers: Modifiers::default(), phase: scroll_phase(*phase) })
        }
        fresco_client::Event::PointerMagnify { x, y, scale, phase, .. } => {
            Some(Event::Magnify { at: Point::new(*x, *y), scale: *scale, phase: scroll_phase(*phase) })
        }
        fresco_client::Event::Drop { x, y, .. } => Some(Event::Drop { at: Point::new(*x, *y) }),
        // Window lifecycle events not yet routed through Pergola's
        // input system — the embedder handles them at the loop level.
        fresco_client::Event::Resized { .. }
        | fresco_client::Event::FocusChanged { .. }
        | fresco_client::Event::VisibilityChanged { .. }
        | fresco_client::Event::CloseRequested { .. }
        // Window lifecycle (create/destroy) is a WM concern, not app input.
        | fresco_client::Event::WindowCreated { .. }
        | fresco_client::Event::WindowDestroyed { .. }
        | fresco_client::Event::WindowMinSize { .. }
        | fresco_client::Event::WindowActivate { .. }
        // The output changed mode: the App's window keeps its size.
        | fresco_client::Event::DisplayChanged(_)
        // The system appearance: the App's theme follows it, not input.
        | fresco_client::Event::Appearance(_)
        // Pergola apps do not span monitors; games do.
        | fresco_client::Event::Span(_)
        // Pop-ups are the window's own business (Menu, Dropdown), not views'.
        | fresco_client::Event::PopupPlaced { .. }
        | fresco_client::Event::PopupDismissed { .. }
        // The bar's alone: a pop-up it granted opened or went.
        | fresco_client::Event::PopupHosted { .. }
        // Pergola draws no filled paths yet, so it has none to fall back for.
        | fresco_client::Event::FillsDropped { .. }
        | fresco_client::Event::AnimationFinished(_)
        // Over a renderer budget: the embedder evicts (a DocumentView drops
        // bands far from the viewport), at the loop level.
        | fresco_client::Event::BudgetRefused { .. }
        // The window's embed token goes to limend, not to views.
        | fresco_client::Event::EmbedToken { .. }
        // Swipes go to the WM only.
        | fresco_client::Event::Swipe { .. }
        // Drag hover (no drop highlight yet) and the end of a drag this
        // window started (Pergola starts none yet).
        | fresco_client::Event::DragEnter { .. }
        | fresco_client::Event::DragOver { .. }
        | fresco_client::Event::DragLeave { .. }
        | fresco_client::Event::DragEnd { .. }
        // Video layers & zero-copy SHM slots: Pergola makes none yet.
        | fresco_client::Event::VideoPresented { .. }
        | fresco_client::Event::VideoReleased { .. }
        | fresco_client::Event::SlotReleased { .. }
        // Gamepads: the app reads them with pergola-gamepad, at the loop
        // level, as it does focus.
        | fresco_client::Event::GamepadConnect { .. }
        | fresco_client::Event::GamepadDisconnect { .. }
        | fresco_client::Event::GamepadButton { .. }
        | fresco_client::Event::GamepadAxis { .. }
        | fresco_client::Event::GamepadClaim { .. }
        | fresco_client::Event::Unknown { .. } => None,
    }
}

fn scroll_phase(phase: u8) -> ScrollPhase {
    use fresco_protocol::scroll_phase as p;
    match phase {
        p::BEGIN => ScrollPhase::Begin,
        p::UPDATE => ScrollPhase::Update,
        p::END => ScrollPhase::End,
        _ => ScrollPhase::None,
    }
}

/// fresco-client packs modifiers into a single byte. The bit layout
/// follows USB HID modifier byte: shift = bits 1|5, ctrl = bits 0|4,
/// alt = bits 2|6, meta/gui = bits 3|7.
fn decode_modifiers(byte: u8) -> Modifiers {
    Modifiers {
        ctrl:  byte & 0b0001_0001 != 0,
        shift: byte & 0b0010_0010 != 0,
        alt:   byte & 0b0100_0100 != 0,
        meta:  byte & 0b1000_1000 != 0,
    }
}

/// Resolve an HID usage code (USB HID page 0x07) to a logical Key
/// + the printable character it produces (if any), respecting
/// shift state for casing.
fn decode_key(hid: u16, mods: &Modifiers) -> (Key, String) {
    // a–z: 0x04..=0x1D
    if (0x04..=0x1D).contains(&hid) {
        let lower = (b'a' + (hid - 0x04) as u8) as char;
        let c = if mods.shift { lower.to_ascii_uppercase() } else { lower };
        return (Key::Char, c.to_string());
    }
    // 1234567890: 0x1E..=0x27
    if (0x1E..=0x27).contains(&hid) {
        // HID weirdness: 0x1E is '1', 0x27 is '0'.
        let table_unshifted = ['1','2','3','4','5','6','7','8','9','0'];
        let table_shifted   = ['!','@','#','$','%','^','&','*','(',')'];
        let i = (hid - 0x1E) as usize;
        let c = if mods.shift { table_shifted[i] } else { table_unshifted[i] };
        return (Key::Char, c.to_string());
    }

    match hid {
        0x28 => (Key::Enter,     String::new()),
        0x29 => (Key::Escape,    String::new()),
        0x2A => (Key::Backspace, String::new()),
        0x2B => (Key::Tab,       String::new()),
        0x2C => (Key::Char,      " ".into()),                    // spacebar
        0x2D => (Key::Char,      if mods.shift { "_".into() } else { "-".into() }),  // -/_
        0x2E => (Key::Char,      if mods.shift { "+".into() } else { "=".into() }),  // =/+
        0x2F => (Key::Char,      if mods.shift { "{".into() } else { "[".into() }),
        0x30 => (Key::Char,      if mods.shift { "}".into() } else { "]".into() }),
        0x31 => (Key::Char,      if mods.shift { "|".into() } else { "\\".into() }),
        0x33 => (Key::Char,      if mods.shift { ":".into() } else { ";".into() }),
        0x34 => (Key::Char,      if mods.shift { "\"".into() } else { "'".into() }),
        0x36 => (Key::Char,      if mods.shift { "<".into() } else { ",".into() }),
        0x37 => (Key::Char,      if mods.shift { ">".into() } else { ".".into() }),
        0x38 => (Key::Char,      if mods.shift { "?".into() } else { "/".into() }),
        0x4C => (Key::Delete,    String::new()),
        0x4F => (Key::Right,     String::new()),
        0x50 => (Key::Left,      String::new()),
        0x51 => (Key::Down,      String::new()),
        0x52 => (Key::Up,        String::new()),
        0x4A => (Key::Home,      String::new()),
        0x4D => (Key::End,       String::new()),
        0x4B => (Key::PageUp,    String::new()),
        0x4E => (Key::PageDown,  String::new()),
        0x3A..=0x45 => (Key::F((hid - 0x3A + 1) as u8), String::new()),
        // Anything else: use Char with empty content — the Down event
        // still reaches handlers that want to react to non-printable
        // keys, but TextField won't append anything.
        _ => (Key::Char, String::new()),
    }
}

#[cfg(test)]
mod function_key_tests {
    use super::*;

    #[test]
    fn function_keys_decode_by_number_and_modifiers_are_the_hid_byte() {
        let none = decode_modifiers(0);
        assert_eq!(decode_key(0x3A, &none).0, Key::F(1));
        assert_eq!(decode_key(0x3F, &none).0, Key::F(6));
        assert_eq!(decode_key(0x45, &none).0, Key::F(12));
        let m = decode_modifiers(0x10);
        assert!(m.ctrl && !m.shift, "right Ctrl");
        let m = decode_modifiers(0x02);
        assert!(m.shift && !m.ctrl, "left Shift");
    }
}
