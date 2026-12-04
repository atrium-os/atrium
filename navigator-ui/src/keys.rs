//! The Navigator's keyboard map (docs/spec/navigator-ui.md §9). System
//! shortcuts go to Forum first; these are what reaches the window.

use pergola::{Event, Key, KeyEventKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    FocusWhere,
    NewTrail,
    NewUnrecorded,
    /// Ctrl-N: the New window menu, a window in another persona (§2.4).
    NewWindow,
    PutAway,
    BringBack,
    Back,
    Forward,
    NextTrail,
    PrevTrail,
    /// Ctrl-1…9, from 1.
    Nth(usize),
    ToggleRail,
    Keep,
    Mute,
    ToggleStatus,
    /// Ctrl-F: the find bar.
    Find,
    /// Ctrl-H: the history view.
    History,
    /// Ctrl-plus, Ctrl-minus, Ctrl-0 with the chrome focused (in the page
    /// they are its ScrollView's): the page's zoom, remembered (§7).
    ZoomIn,
    ZoomOut,
    ZoomReset,
    /// Ctrl-R: the current version of the page, fetched again (§5.5).
    Reload,
    /// Ctrl-P: the page on screen, printed through the system's print
    /// sheet (printing.md §5.1).
    Print,
    /// Ctrl-Shift-P / Cmd-Shift-P: the Atrium Command Palette (§17).
    CommandPalette,
    /// F6, Shift-F6: the keys go to the next (previous) of rail, toolbar
    /// and page (§9).
    NextRegion,
    PrevRegion,
}

/// The action a key press asks for, if it is one of §9's. Escape is the
/// shell's: it closes whatever is on top.
pub fn action(ev: &Event) -> Option<Action> {
    let Event::Key { kind: KeyEventKind::Down, key, modifiers: m, chars } = ev else { return None };
    let c = chars.to_ascii_lowercase();
    if *key == Key::F(6) && !m.ctrl && !m.alt {
        return Some(if m.shift { Action::PrevRegion } else { Action::NextRegion });
    }
    if atrium_chrome::palette_trigger_hit(ev) {
        return Some(Action::CommandPalette);
    }
    if m.alt && !m.ctrl {
        return match key {
            Key::Left => Some(Action::Back),
            Key::Right => Some(Action::Forward),
            _ => None,
        };
    }
    if !m.ctrl || m.alt || m.meta {
        return None;
    }
    match key {
        Key::Tab => return Some(if m.shift { Action::PrevTrail } else { Action::NextTrail }),
        Key::Char => {}
        _ => return None,
    }
    Some(match (c.as_str(), m.shift) {
        ("l", false) => Action::FocusWhere,
        ("t", false) => Action::NewTrail,
        ("t", true) => Action::BringBack,
        ("n", true) => Action::NewUnrecorded,
        ("n", false) => Action::NewWindow,
        ("w", false) => Action::PutAway,
        ("b", false) => Action::ToggleRail,
        ("d", false) => Action::Keep,
        ("m", false) => Action::Mute,
        ("/", _) | ("?", true) => Action::ToggleStatus,
        ("f", false) => Action::Find,
        ("h", false) => Action::History,
        ("r", false) => Action::Reload,
        ("p", false) => Action::Print,
        ("+" | "=", _) => Action::ZoomIn,
        ("-", false) => Action::ZoomOut,
        ("0", false) => Action::ZoomReset,
        (d, false) if matches!(d.as_bytes(), [b'1'..=b'9']) => Action::Nth(d.parse().ok()?),
        _ => return None,
    })
}

/// A key the page child handed back (limen `ToParent::Key`), as the
/// event the map reads.
pub fn from_child(key: limen::doc_viewer::ChromeKey, chars: &str, ctrl: bool, shift: bool, alt: bool) -> Event {
    use limen::doc_viewer::ChromeKey as C;
    let key = match key {
        C::Char => Key::Char,
        C::Tab => Key::Tab,
        C::Left => Key::Left,
        C::Right => Key::Right,
        C::Escape => Key::Escape,
        C::F6 => Key::F(6),
    };
    Event::Key { kind: KeyEventKind::Down, key, modifiers: pergola::Modifiers { ctrl, shift, alt, meta: false }, chars: chars.into() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pergola::Modifiers;

    fn k(key: Key, chars: &str, ctrl: bool, shift: bool, alt: bool) -> Event {
        Event::Key { kind: KeyEventKind::Down, key, modifiers: Modifiers { ctrl, shift, alt, meta: false }, chars: chars.into() }
    }

    #[test]
    fn map() {
        assert_eq!(action(&k(Key::Char, "l", true, false, false)), Some(Action::FocusWhere));
        assert_eq!(action(&k(Key::Char, "T", true, true, false)), Some(Action::BringBack));
        assert_eq!(action(&k(Key::Char, "N", true, true, false)), Some(Action::NewUnrecorded));
        assert_eq!(action(&k(Key::Tab, "", true, true, false)), Some(Action::PrevTrail));
        assert_eq!(action(&k(Key::Left, "", false, false, true)), Some(Action::Back));
        assert_eq!(action(&k(Key::Char, "3", true, false, false)), Some(Action::Nth(3)));
        assert_eq!(action(&k(Key::Char, "9", true, false, false)), Some(Action::Nth(9)));
        assert_eq!(action(&k(Key::Char, "0", true, false, false)), Some(Action::ZoomReset));
        assert_eq!(action(&k(Key::F(6), "", false, false, false)), Some(Action::NextRegion));
        assert_eq!(action(&k(Key::F(6), "", false, true, false)), Some(Action::PrevRegion));
        assert_eq!(action(&from_child(limen::doc_viewer::ChromeKey::F6, "", false, false, false)), Some(Action::NextRegion));
        assert_eq!(action(&k(Key::Char, "+", true, true, false)), Some(Action::ZoomIn));
        assert_eq!(action(&k(Key::Char, "f", true, false, false)), Some(Action::Find));
        assert_eq!(action(&k(Key::Char, "H", true, false, false)), Some(Action::History));
        assert_eq!(action(&k(Key::Char, "p", true, false, false)), Some(Action::Print));
        assert_eq!(action(&k(Key::Char, "P", true, true, false)), Some(Action::CommandPalette));
        assert_eq!(action(&k(Key::Char, "p", true, true, false)), Some(Action::CommandPalette));
        let cmd_shift_p = Event::Key {
            kind: KeyEventKind::Down,
            key: Key::Char,
            modifiers: Modifiers { meta: true, shift: true, ..Default::default() },
            chars: "P".into(),
        };
        assert_eq!(action(&cmd_shift_p), Some(Action::CommandPalette));
        assert_eq!(action(&k(Key::Char, "l", false, false, false)), None);
        let up = Event::Key { kind: KeyEventKind::Up, key: Key::Char, modifiers: Modifiers { ctrl: true, ..Default::default() }, chars: "l".into() };
        assert_eq!(action(&up), None);
    }
}
