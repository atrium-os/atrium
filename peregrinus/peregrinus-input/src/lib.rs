//! `peregrinus-input` — HID Page `0x07` key translation, HiDPI coordinate
//! conversion, and host-isolated Tabula activation token ledger.

pub mod activation;
pub mod hidpi;
pub mod keymap;

pub use activation::{ActivationLedger, ACTIVATION_NONE, MAX_ACTIVATION_AGE, MAX_LEDGER_WINDOWS};
pub use hidpi::{
    device_px_to_pt, point_in_device_px, point_to_logical, pt_to_device_px, pt_to_device_u32,
    scale_factor, size_in_device_px, DEFAULT_SCALE_MILLI,
};
pub use keymap::{
    evdev_to_xkb_keycode, hid_to_ascii, hid_to_evdev, hid_to_set1_scancode, hid_to_utf16,
    hid_to_vk, hid_to_win, mod_bits, vk, WinKey,
};
