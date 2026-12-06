use std::time::{Duration, Instant};

use peregrinus_input::{
    device_px_to_pt, evdev_to_xkb_keycode, hid_to_ascii, hid_to_evdev, hid_to_set1_scancode,
    hid_to_utf16, hid_to_vk, hid_to_win, mod_bits, point_in_device_px, point_to_logical,
    pt_to_device_px, pt_to_device_u32, scale_factor, size_in_device_px, vk, ActivationLedger,
    ACTIVATION_NONE, MAX_ACTIVATION_AGE, MAX_LEDGER_WINDOWS,
};

#[test]
fn hid_to_windows_vk_scancode_and_ascii_shift_capslock() {
    // 'a' (0x04) with no modifiers -> 'a', VK_A (0x41), Set1 0x1E
    let a = hid_to_win(0x04, 0, false).unwrap();
    assert_eq!(a.vk, 0x41);
    assert_eq!(a.scancode, 0x1E);
    assert!(!a.extended);
    assert_eq!(a.set1_code(), 0x1E);
    assert_eq!(a.utf16, Some(u16::from(b'a')));

    // CapsLock flips alpha case -> 'A', Shift+CapsLock cancels -> 'a'
    assert_eq!(hid_to_ascii(0x04, false, true), Some(b'A'));
    assert_eq!(hid_to_ascii(0x04, true, true), Some(b'a'));
    assert_eq!(hid_to_ascii(0x04, true, false), Some(b'A'));

    // CapsLock does NOT shift digits or punctuation; Shift DOES.
    assert_eq!(hid_to_ascii(0x1E, false, true), Some(b'1'));
    assert_eq!(hid_to_ascii(0x1E, true, true), Some(b'!'));
    assert_eq!(hid_to_ascii(0x36, false, true), Some(b','));
    assert_eq!(hid_to_ascii(0x36, true, false), Some(b'<'));

    // Ctrl+C produces 0x03; Alt/Gui suppresses UTF-16 char.
    assert_eq!(hid_to_utf16(0x06, mod_bits::LCTRL, false), Some(0x03));
    assert_eq!(hid_to_utf16(0x06, mod_bits::LALT, false), None);
    assert_eq!(hid_to_utf16(0x06, mod_bits::LGUI, false), None);

    // Extended Set-1 keys (Up arrow 0x52, RCtrl 0xE4, KP Enter 0x58).
    let up = hid_to_win(0x52, 0, false).unwrap();
    assert_eq!(up.vk, vk::VK_UP);
    assert_eq!((up.scancode, up.extended), (0x48, true));
    assert_eq!(up.set1_code(), 0xE048);
    assert_eq!(up.utf16, None);

    assert_eq!(hid_to_set1_scancode(0xE4), Some((0x1D, true)));
    assert_eq!(hid_to_vk(0xE4), Some(vk::VK_RCONTROL));
    assert_eq!(hid_to_set1_scancode(0x58), Some((0x1C, true)));

    // Unknown HID usage returns None cleanly.
    assert_eq!(hid_to_win(0x00, 0, false), None);
    assert_eq!(hid_to_win(0xFFFF, 0, false), None);
}

#[test]
fn hid_to_linux_evdev_and_xkb() {
    assert_eq!(hid_to_evdev(0x04), Some(30)); // KEY_A
    assert_eq!(hid_to_evdev(0x28), Some(28)); // KEY_ENTER
    assert_eq!(hid_to_evdev(0x29), Some(1)); // KEY_ESC
    assert_eq!(hid_to_evdev(0x52), Some(103)); // KEY_UP
    assert_eq!(hid_to_evdev(0xE0), Some(29)); // KEY_LEFTCTRL
    assert_eq!(hid_to_evdev(0xE4), Some(97)); // KEY_RIGHTCTRL
    assert_eq!(hid_to_evdev(0xE3), Some(125)); // KEY_LEFTMETA
    assert_eq!(evdev_to_xkb_keycode(30), Some(38));
    assert_eq!(hid_to_evdev(0x9999), None);
}

#[test]
fn hidpi_scaling_roundtrip_matches_fresco_scale_milli() {
    assert_eq!(scale_factor(0), 1.0);
    assert_eq!(scale_factor(1500), 1.5);
    assert_eq!(pt_to_device_px(100.0, 1500), 150.0);
    assert_eq!(device_px_to_pt(150.0, 1500), 100.0);
    assert_eq!(pt_to_device_u32(853.5, 1500), 1280);
    assert_eq!(pt_to_device_u32(0.0, 1500), 1);
    assert_eq!(point_in_device_px(10.0, 20.0, 2000), (20.0, 40.0));
    assert_eq!(point_to_logical(20.0, 40.0, 2000), (10.0, 20.0));
    assert_eq!(size_in_device_px(1280, 720, 1500), (1920, 1080));
}

#[test]
fn activation_ledger_single_use_focus_and_ttl_enforced() {
    let mut ledger = ActivationLedger::new();
    let t0 = Instant::now();
    let tok = [0xA5; 16];

    // Zero token and window 0 are ignored (fail closed).
    ledger.record(1, ACTIVATION_NONE, t0);
    assert!(ledger.is_empty());
    ledger.record(0, tok, t0);
    assert!(ledger.is_empty());

    // Record valid token for window 1.
    ledger.record(1, tok, t0);
    assert_eq!(ledger.len(), 1);

    // Unfocused or wrong focused window must NOT succeed and must NOT burn token.
    assert_eq!(ledger.take_for_clipboard(1, None, t0), None);
    assert_eq!(ledger.take_for_clipboard(1, Some(2), t0), None);
    assert_eq!(ledger.len(), 1);

    // Focused window within 1s succeeds once, then second consume fails.
    let within = t0 + Duration::from_millis(900);
    assert_eq!(ledger.take_for_clipboard(1, Some(1), within), Some(tok));
    assert_eq!(ledger.take_for_clipboard(1, Some(1), within), None);
    assert!(ledger.is_empty());

    // Exact 1s boundary succeeds; > 1s expires and is evicted.
    let tok2 = [0x5A; 16];
    ledger.record(2, tok2, t0);
    assert_eq!(
        ledger.take_for_clipboard(2, Some(2), t0 + MAX_ACTIVATION_AGE),
        Some(tok2)
    );

    let tok3 = [0x33; 16];
    ledger.record(3, tok3, t0);
    let expired = t0 + MAX_ACTIVATION_AGE + Duration::from_millis(1);
    assert_eq!(ledger.take_for_clipboard(3, Some(3), expired), None);
    assert!(ledger.is_empty());

    // Capacity bound enforced when many distinct windows record tokens.
    for w in 1..=(MAX_LEDGER_WINDOWS as u32 + 10) {
        ledger.record(w, [0x77; 16], t0);
    }
    assert!(ledger.len() <= MAX_LEDGER_WINDOWS);
}
