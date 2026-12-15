//! USB HID Usage Page `0x07` (Keyboard/Keypad) translations to:
//! - Windows Virtual-Key (`VK_*`) + AT Set-1 scancode + Shift/CapsLock-aware ASCII/UTF-16
//! - Linux `evdev` keycode (and `evdev + 8` XKB/Wayland keycode)

/// HID modifier byte bitfield (`fresco_protocol::InputKeyEvent::modifiers`).
pub mod mod_bits {
    pub const LCTRL: u8 = 0x01;
    pub const LSHIFT: u8 = 0x02;
    pub const LALT: u8 = 0x04;
    pub const LGUI: u8 = 0x08;
    pub const RCTRL: u8 = 0x10;
    pub const RSHIFT: u8 = 0x20;
    pub const RALT: u8 = 0x40;
    pub const RGUI: u8 = 0x80;

    pub const CTRL: u8 = LCTRL | RCTRL;
    pub const SHIFT: u8 = LSHIFT | RSHIFT;
    pub const ALT: u8 = LALT | RALT;
    pub const GUI: u8 = LGUI | RGUI;

    #[inline]
    pub const fn is_ctrl(mods: u8) -> bool {
        (mods & CTRL) != 0
    }

    #[inline]
    pub const fn is_shift(mods: u8) -> bool {
        (mods & SHIFT) != 0
    }

    #[inline]
    pub const fn is_alt(mods: u8) -> bool {
        (mods & ALT) != 0
    }

    #[inline]
    pub const fn is_gui(mods: u8) -> bool {
        (mods & GUI) != 0
    }
}

/// Windows Virtual-Key (`VK_*`) constants.
pub mod vk {
    pub const VK_BACK: u16 = 0x08;
    pub const VK_TAB: u16 = 0x09;
    pub const VK_RETURN: u16 = 0x0D;
    pub const VK_PAUSE: u16 = 0x13;
    pub const VK_CAPITAL: u16 = 0x14;
    pub const VK_ESCAPE: u16 = 0x1B;
    pub const VK_SPACE: u16 = 0x20;
    pub const VK_PRIOR: u16 = 0x21;
    pub const VK_NEXT: u16 = 0x22;
    pub const VK_END: u16 = 0x23;
    pub const VK_HOME: u16 = 0x24;
    pub const VK_LEFT: u16 = 0x25;
    pub const VK_UP: u16 = 0x26;
    pub const VK_RIGHT: u16 = 0x27;
    pub const VK_DOWN: u16 = 0x28;
    pub const VK_SNAPSHOT: u16 = 0x2C;
    pub const VK_INSERT: u16 = 0x2D;
    pub const VK_DELETE: u16 = 0x2E;

    pub const VK_LWIN: u16 = 0x5B;
    pub const VK_RWIN: u16 = 0x5C;
    pub const VK_APPS: u16 = 0x5D;

    pub const VK_NUMPAD0: u16 = 0x60;
    pub const VK_NUMPAD1: u16 = 0x61;
    pub const VK_NUMPAD2: u16 = 0x62;
    pub const VK_NUMPAD3: u16 = 0x63;
    pub const VK_NUMPAD4: u16 = 0x64;
    pub const VK_NUMPAD5: u16 = 0x65;
    pub const VK_NUMPAD6: u16 = 0x66;
    pub const VK_NUMPAD7: u16 = 0x67;
    pub const VK_NUMPAD8: u16 = 0x68;
    pub const VK_NUMPAD9: u16 = 0x69;
    pub const VK_MULTIPLY: u16 = 0x6A;
    pub const VK_ADD: u16 = 0x6B;
    pub const VK_SUBTRACT: u16 = 0x6D;
    pub const VK_DECIMAL: u16 = 0x6E;
    pub const VK_DIVIDE: u16 = 0x6F;

    pub const VK_F1: u16 = 0x70;
    pub const VK_F12: u16 = 0x7B;
    pub const VK_F13: u16 = 0x7C;
    pub const VK_F24: u16 = 0x87;

    pub const VK_NUMLOCK: u16 = 0x90;
    pub const VK_SCROLL: u16 = 0x91;
    pub const VK_OEM_NEC_EQUAL: u16 = 0x92;

    pub const VK_LSHIFT: u16 = 0xA0;
    pub const VK_RSHIFT: u16 = 0xA1;
    pub const VK_LCONTROL: u16 = 0xA2;
    pub const VK_RCONTROL: u16 = 0xA3;
    pub const VK_LMENU: u16 = 0xA4;
    pub const VK_RMENU: u16 = 0xA5;

    pub const VK_OEM_1: u16 = 0xBA; // ';:'
    pub const VK_OEM_PLUS: u16 = 0xBB; // '=+'
    pub const VK_OEM_COMMA: u16 = 0xBC; // ',<'
    pub const VK_OEM_MINUS: u16 = 0xBD; // '-_'
    pub const VK_OEM_PERIOD: u16 = 0xBE; // '.>'
    pub const VK_OEM_2: u16 = 0xBF; // '/?'
    pub const VK_OEM_3: u16 = 0xC0; // '`~'
    pub const VK_OEM_4: u16 = 0xDB; // '[{'
    pub const VK_OEM_5: u16 = 0xDC; // '\|'
    pub const VK_OEM_6: u16 = 0xDD; // ']}'
    pub const VK_OEM_7: u16 = 0xDE; // ''"'
    pub const VK_OEM_102: u16 = 0xE2; // ISO '\|'
}

/// Resolved Windows keyboard translation for a HID Page `0x07` usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WinKey {
    /// Windows Virtual-Key (`VK_*`).
    pub vk: u16,
    /// AT Set-1 make scancode (`0x01..=0x7F`).
    pub scancode: u8,
    /// Whether the Set-1 scancode carries an `0xE0` extended prefix.
    pub extended: bool,
    /// Translated UTF-16 code unit (Shift/CapsLock/Ctrl aware), if any.
    pub utf16: Option<u16>,
}

impl WinKey {
    /// Combined 16-bit Set-1 scancode (`0xE000 | scancode` when `extended`).
    #[inline]
    pub const fn set1_code(&self) -> u16 {
        if self.extended {
            0xE000 | (self.scancode as u16)
        } else {
            self.scancode as u16
        }
    }
}

#[derive(Clone, Copy)]
struct KeyEntry {
    vk: u16,
    scancode: u8,
    extended: bool,
    evdev: u16,
}

const fn entry(vk: u16, scancode: u8, extended: bool, evdev: u16) -> KeyEntry {
    KeyEntry {
        vk,
        scancode,
        extended,
        evdev,
    }
}

const fn lookup_entry(hid_usage: u16) -> Option<KeyEntry> {
    const ALPHA: [KeyEntry; 26] = [
        entry(0x41, 0x1E, false, 30), // A
        entry(0x42, 0x30, false, 48), // B
        entry(0x43, 0x2E, false, 46), // C
        entry(0x44, 0x20, false, 32), // D
        entry(0x45, 0x12, false, 18), // E
        entry(0x46, 0x21, false, 33), // F
        entry(0x47, 0x22, false, 34), // G
        entry(0x48, 0x23, false, 35), // H
        entry(0x49, 0x17, false, 23), // I
        entry(0x4A, 0x24, false, 36), // J
        entry(0x4B, 0x25, false, 37), // K
        entry(0x4C, 0x26, false, 38), // L
        entry(0x4D, 0x32, false, 50), // M
        entry(0x4E, 0x31, false, 49), // N
        entry(0x4F, 0x18, false, 24), // O
        entry(0x50, 0x19, false, 25), // P
        entry(0x51, 0x10, false, 16), // Q
        entry(0x52, 0x13, false, 19), // R
        entry(0x53, 0x1F, false, 31), // S
        entry(0x54, 0x14, false, 20), // T
        entry(0x55, 0x16, false, 22), // U
        entry(0x56, 0x2F, false, 47), // V
        entry(0x57, 0x11, false, 17), // W
        entry(0x58, 0x2D, false, 45), // X
        entry(0x59, 0x15, false, 21), // Y
        entry(0x5A, 0x2C, false, 44), // Z
    ];

    match hid_usage {
        0x04..=0x1D => Some(ALPHA[(hid_usage - 0x04) as usize]),
        // Digits 1..=9 (0x1E..=0x26) and 0 (0x27)
        0x1E..=0x26 => {
            let n = hid_usage - 0x1E; // 0..=8 -> '1'..'9'
            Some(entry(0x31 + n, (0x02 + n) as u8, false, 2 + n))
        }
        0x27 => Some(entry(0x30, 0x0B, false, 11)), // 0
        0x28 => Some(entry(vk::VK_RETURN, 0x1C, false, 28)),
        0x29 => Some(entry(vk::VK_ESCAPE, 0x01, false, 1)),
        0x2A => Some(entry(vk::VK_BACK, 0x0E, false, 14)),
        0x2B => Some(entry(vk::VK_TAB, 0x0F, false, 15)),
        0x2C => Some(entry(vk::VK_SPACE, 0x39, false, 57)),
        0x2D => Some(entry(vk::VK_OEM_MINUS, 0x0C, false, 12)),
        0x2E => Some(entry(vk::VK_OEM_PLUS, 0x0D, false, 13)),
        0x2F => Some(entry(vk::VK_OEM_4, 0x1A, false, 26)),
        0x30 => Some(entry(vk::VK_OEM_6, 0x1B, false, 27)),
        0x31 | 0x32 => Some(entry(vk::VK_OEM_5, 0x2B, false, 43)),
        0x33 => Some(entry(vk::VK_OEM_1, 0x27, false, 39)),
        0x34 => Some(entry(vk::VK_OEM_7, 0x28, false, 40)),
        0x35 => Some(entry(vk::VK_OEM_3, 0x29, false, 41)),
        0x36 => Some(entry(vk::VK_OEM_COMMA, 0x33, false, 51)),
        0x37 => Some(entry(vk::VK_OEM_PERIOD, 0x34, false, 52)),
        0x38 => Some(entry(vk::VK_OEM_2, 0x35, false, 53)),
        0x39 => Some(entry(vk::VK_CAPITAL, 0x3A, false, 58)),
        0x3A..=0x43 => {
            let n = hid_usage - 0x3A;
            Some(entry(vk::VK_F1 + n, (0x3B + n) as u8, false, 59 + n))
        }
        0x44 => Some(entry(vk::VK_F1 + 10, 0x57, false, 87)),
        0x45 => Some(entry(vk::VK_F12, 0x58, false, 88)),
        0x46 => Some(entry(vk::VK_SNAPSHOT, 0x37, true, 99)),
        0x47 => Some(entry(vk::VK_SCROLL, 0x46, false, 70)),
        0x48 => Some(entry(vk::VK_PAUSE, 0x45, false, 119)),
        0x49 => Some(entry(vk::VK_INSERT, 0x52, true, 110)),
        0x4A => Some(entry(vk::VK_HOME, 0x47, true, 102)),
        0x4B => Some(entry(vk::VK_PRIOR, 0x49, true, 104)),
        0x4C => Some(entry(vk::VK_DELETE, 0x53, true, 111)),
        0x4D => Some(entry(vk::VK_END, 0x4F, true, 107)),
        0x4E => Some(entry(vk::VK_NEXT, 0x51, true, 109)),
        0x4F => Some(entry(vk::VK_RIGHT, 0x4D, true, 106)),
        0x50 => Some(entry(vk::VK_LEFT, 0x4B, true, 105)),
        0x51 => Some(entry(vk::VK_DOWN, 0x50, true, 108)),
        0x52 => Some(entry(vk::VK_UP, 0x48, true, 103)),
        0x53 => Some(entry(vk::VK_NUMLOCK, 0x45, false, 69)),
        0x54 => Some(entry(vk::VK_DIVIDE, 0x35, true, 98)),
        0x55 => Some(entry(vk::VK_MULTIPLY, 0x37, false, 55)),
        0x56 => Some(entry(vk::VK_SUBTRACT, 0x4A, false, 74)),
        0x57 => Some(entry(vk::VK_ADD, 0x4E, false, 78)),
        0x58 => Some(entry(vk::VK_RETURN, 0x1C, true, 96)),
        0x59 => Some(entry(vk::VK_NUMPAD1, 0x4F, false, 79)),
        0x5A => Some(entry(vk::VK_NUMPAD2, 0x50, false, 80)),
        0x5B => Some(entry(vk::VK_NUMPAD3, 0x51, false, 81)),
        0x5C => Some(entry(vk::VK_NUMPAD4, 0x4B, false, 75)),
        0x5D => Some(entry(vk::VK_NUMPAD5, 0x4C, false, 76)),
        0x5E => Some(entry(vk::VK_NUMPAD6, 0x4D, false, 77)),
        0x5F => Some(entry(vk::VK_NUMPAD7, 0x47, false, 71)),
        0x60 => Some(entry(vk::VK_NUMPAD8, 0x48, false, 72)),
        0x61 => Some(entry(vk::VK_NUMPAD9, 0x49, false, 73)),
        0x62 => Some(entry(vk::VK_NUMPAD0, 0x52, false, 82)),
        0x63 => Some(entry(vk::VK_DECIMAL, 0x53, false, 83)),
        0x64 => Some(entry(vk::VK_OEM_102, 0x56, false, 86)),
        0x65 => Some(entry(vk::VK_APPS, 0x5D, true, 127)),
        0x67 => Some(entry(vk::VK_OEM_NEC_EQUAL, 0x59, false, 117)),
        0x68..=0x72 => {
            let n = hid_usage - 0x68;
            Some(entry(vk::VK_F13 + n, (0x64 + n) as u8, false, 183 + n))
        }
        0x73 => Some(entry(vk::VK_F24, 0x76, false, 194)),
        0xE0 => Some(entry(vk::VK_LCONTROL, 0x1D, false, 29)),
        0xE1 => Some(entry(vk::VK_LSHIFT, 0x2A, false, 42)),
        0xE2 => Some(entry(vk::VK_LMENU, 0x38, false, 56)),
        0xE3 => Some(entry(vk::VK_LWIN, 0x5B, true, 125)),
        0xE4 => Some(entry(vk::VK_RCONTROL, 0x1D, true, 97)),
        0xE5 => Some(entry(vk::VK_RSHIFT, 0x36, false, 54)),
        0xE6 => Some(entry(vk::VK_RMENU, 0x38, true, 100)),
        0xE7 => Some(entry(vk::VK_RWIN, 0x5C, true, 126)),
        _ => None,
    }
}

/// Map a USB HID Page `0x07` usage to a Windows Virtual-Key (`VK_*`).
#[inline]
pub const fn hid_to_vk(hid_usage: u16) -> Option<u16> {
    match lookup_entry(hid_usage) {
        Some(e) => Some(e.vk),
        None => None,
    }
}

/// Map a USB HID Page `0x07` usage to `(at_set1_scancode, extended)`.
#[inline]
pub const fn hid_to_set1_scancode(hid_usage: u16) -> Option<(u8, bool)> {
    match lookup_entry(hid_usage) {
        Some(e) => Some((e.scancode, e.extended)),
        None => None,
    }
}

/// Map a USB HID Page `0x07` usage to a Linux `evdev` `KEY_*` code.
#[inline]
pub const fn hid_to_evdev(hid_usage: u16) -> Option<u16> {
    match lookup_entry(hid_usage) {
        Some(e) => Some(e.evdev),
        None => None,
    }
}

/// Convert a Linux `evdev` keycode to an XKB / Wayland `wl_keyboard` keycode (`evdev + 8`).
#[inline]
pub const fn evdev_to_xkb_keycode(evdev: u16) -> Option<u16> {
    evdev.checked_add(8)
}

/// Translate a USB HID Page `0x07` usage to US-ANSI ASCII (`Shift` + `CapsLock` aware).
///
/// Letters (`A..=Z`) honor `shift ^ caps_lock`. Digits and punctuation honor `shift`
/// only (CapsLock does not shift numbers or symbols). Whitespace/control keys
/// (`Enter`, `Escape`, `Backspace`, `Tab`, `Space`) return `\r`, `\x1b`, `\x08`, `\t`, `' '`.
pub const fn hid_to_ascii(hid_usage: u16, shift: bool, caps_lock: bool) -> Option<u8> {
    let upper_alpha = shift ^ caps_lock;
    match hid_usage {
        0x04..=0x1D => {
            let offset = (hid_usage - 0x04) as u8;
            let base = if upper_alpha { b'A' } else { b'a' };
            Some(base + offset)
        }
        0x1E => Some(if shift { b'!' } else { b'1' }),
        0x1F => Some(if shift { b'@' } else { b'2' }),
        0x20 => Some(if shift { b'#' } else { b'3' }),
        0x21 => Some(if shift { b'$' } else { b'4' }),
        0x22 => Some(if shift { b'%' } else { b'5' }),
        0x23 => Some(if shift { b'^' } else { b'6' }),
        0x24 => Some(if shift { b'&' } else { b'7' }),
        0x25 => Some(if shift { b'*' } else { b'8' }),
        0x26 => Some(if shift { b'(' } else { b'9' }),
        0x27 => Some(if shift { b')' } else { b'0' }),
        0x28 | 0x58 => Some(b'\r'),
        0x29 => Some(0x1B),
        0x2A => Some(0x08),
        0x2B => Some(b'\t'),
        0x2C => Some(b' '),
        0x2D => Some(if shift { b'_' } else { b'-' }),
        0x2E => Some(if shift { b'+' } else { b'=' }),
        0x2F => Some(if shift { b'{' } else { b'[' }),
        0x30 => Some(if shift { b'}' } else { b']' }),
        0x31 | 0x32 => Some(if shift { b'|' } else { b'\\' }),
        0x33 => Some(if shift { b':' } else { b';' }),
        0x34 => Some(if shift { b'"' } else { b'\'' }),
        0x35 => Some(if shift { b'~' } else { b'`' }),
        0x36 => Some(if shift { b'<' } else { b',' }),
        0x37 => Some(if shift { b'>' } else { b'.' }),
        0x38 => Some(if shift { b'?' } else { b'/' }),
        0x54 => Some(b'/'),
        0x55 => Some(b'*'),
        0x56 => Some(b'-'),
        0x57 => Some(b'+'),
        0x64 => Some(if shift { b'|' } else { b'\\' }),
        0x67 => Some(b'='),
        _ => None,
    }
}

/// Translate a USB HID Page `0x07` usage + modifier bitfield (`mod_bits::*`) to UTF-16.
pub const fn hid_to_utf16(hid_usage: u16, modifiers: u8, caps_lock: bool) -> Option<u16> {
    if mod_bits::is_alt(modifiers) || mod_bits::is_gui(modifiers) {
        return None;
    }
    if mod_bits::is_ctrl(modifiers) {
        return match hid_usage {
            0x04..=0x1D => Some((hid_usage - 0x04) + 1), // Ctrl+A..Z -> 0x01..=0x1A
            _ => None,
        };
    }
    match hid_to_ascii(hid_usage, mod_bits::is_shift(modifiers), caps_lock) {
        Some(b) => Some(b as u16),
        None => None,
    }
}

/// Full Windows keyboard translation (`VK_*`, AT Set-1 scancode, UTF-16).
pub const fn hid_to_win(hid_usage: u16, modifiers: u8, caps_lock: bool) -> Option<WinKey> {
    match lookup_entry(hid_usage) {
        Some(e) => Some(WinKey {
            vk: e.vk,
            scancode: e.scancode,
            extended: e.extended,
            utf16: hid_to_utf16(hid_usage, modifiers, caps_lock),
        }),
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exhaustive_hid_u16_keymap_never_panics() {
        for u in 0..=u16::MAX {
            let vk = hid_to_vk(u);
            let sc = hid_to_set1_scancode(u);
            let ev = hid_to_evdev(u);
            assert_eq!(vk.is_some(), sc.is_some());
            assert_eq!(vk.is_some(), ev.is_some());
            if let Some(code) = ev {
                assert!(evdev_to_xkb_keycode(code).is_some());
            }
        }
        assert_eq!(evdev_to_xkb_keycode(u16::MAX), None);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_hid_keymap_total_and_consistent() {
        let usage: u16 = kani::any();
        let mods: u8 = kani::any();
        let caps: bool = kani::any();

        let vk = hid_to_vk(usage);
        let sc = hid_to_set1_scancode(usage);
        let ev = hid_to_evdev(usage);
        let win = hid_to_win(usage, mods, caps);

        assert_eq!(vk.is_some(), sc.is_some());
        assert_eq!(vk.is_some(), ev.is_some());
        assert_eq!(vk.is_some(), win.is_some());

        if let Some(w) = win {
            assert_eq!(Some(w.vk), vk);
            assert_eq!(Some((w.scancode, w.extended)), sc);
            if w.extended {
                assert_eq!(w.set1_code(), 0xE000 | (w.scancode as u16));
            } else {
                assert_eq!(w.set1_code(), w.scancode as u16);
            }
            // All Set-1 make codes fit in 0x01..=0x7F.
            assert!(w.scancode >= 0x01 && w.scancode <= 0x7F);
        }
    }

    #[kani::proof]
    fn prove_hid_ascii_and_utf16_modifier_invariants() {
        let usage: u16 = kani::any();
        let mods: u8 = kani::any();
        let caps: bool = kani::any();

        // Alt or Gui always suppresses text translation.
        if mod_bits::is_alt(mods) || mod_bits::is_gui(mods) {
            assert_eq!(hid_to_utf16(usage, mods, caps), None);
        } else if mod_bits::is_ctrl(mods) {
            let u = hid_to_utf16(usage, mods, caps);
            if (0x04..=0x1D).contains(&usage) {
                assert_eq!(u, Some((usage - 0x04) + 1));
            } else {
                assert_eq!(u, None);
            }
        } else {
            assert_eq!(
                hid_to_utf16(usage, mods, caps),
                hid_to_ascii(usage, mod_bits::is_shift(mods), caps).map(u16::from)
            );
        }

        // CapsLock toggles alpha case with Shift (XOR) and never shifts digits.
        let shift: bool = kani::any();
        if (0x04..=0x1D).contains(&usage) {
            let ch = hid_to_ascii(usage, shift, caps).unwrap();
            if shift ^ caps {
                assert!(ch.is_ascii_uppercase());
            } else {
                assert!(ch.is_ascii_lowercase());
            }
        } else if (0x1E..=0x27).contains(&usage) && !shift {
            let ch = hid_to_ascii(usage, false, caps).unwrap();
            assert!(ch.is_ascii_digit());
        }
    }

    #[kani::proof]
    fn prove_evdev_to_xkb_overflow_safe() {
        let evdev: u16 = kani::any();
        match evdev_to_xkb_keycode(evdev) {
            Some(k) => {
                assert!(evdev <= u16::MAX - 8);
                assert_eq!(k, evdev + 8);
            }
            None => {
                assert!(evdev > u16::MAX - 8);
            }
        }
    }
}
