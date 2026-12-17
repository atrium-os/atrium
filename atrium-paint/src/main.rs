//! atrium-paint — fourth sample Insula app and the
//! first to use the Pergola path.
//!
//! Lifecycle:
//!   1. atrium_init.
//!   2. atrium_window_open  — get a window_id from
//!      the Fresco scene server.
//!   3. atrium_window_fill_rect — paint the whole
//!      window magenta.
//!   4. Loop on atrium_window_poll_event until either
//!      a CLOSE_REQUESTED event arrives OR a deadline
//!      elapses (so a test harness can run us
//!      headlessly without a real X-button).
//!   5. atrium_window_destroy + atrium_exit.
//!
//! Exit code 0 = clean exit; 1 = couldn't reach
//! frescod (no $ATRIUM_FRESCO_SOCKET / connect refused);
//! 2 = window creation failed.

#![deny(clippy::undocumented_unsafe_blocks)]

use atrium::{
    atrium_exit, atrium_init, atrium_log,
    atrium_window_destroy, atrium_window_fill_rect,
    atrium_window_open, atrium_window_poll_event,
    AtriumWindowEvent, ATRIUM_ERR_NO_FRESCO,
    ATRIUM_EV_WINDOW_CLOSE_REQUESTED,
    ATRIUM_LOG_ERROR, ATRIUM_LOG_INFO,
};
use std::ffi::CString;
use std::time::{Duration, Instant};

const MAX_POLL_MS: u64 = 3_600_000;

fn clamp_poll_ms(ms: u64) -> u64 {
    ms.min(MAX_POLL_MS)
}

fn sanitize_cstr_bytes(input: &[u8], out: &mut [u8]) -> usize {
    let n = input.len().min(out.len());
    for i in 0..n {
        out[i] = if input[i] == 0 { b'?' } else { input[i] };
    }
    n
}

fn is_close_event_for_window(kind: u16, ev_window_id: u32, target_window_id: u32) -> bool {
    kind == ATRIUM_EV_WINDOW_CLOSE_REQUESTED && ev_window_id == target_window_id
}

fn to_cstring_lossy(msg: &str) -> CString {
    if let Ok(c) = CString::new(msg) {
        return c;
    }
    let mut sanitized = vec![0u8; msg.len()];
    let n = sanitize_cstr_bytes(msg.as_bytes(), &mut sanitized);
    sanitized.truncate(n);
    CString::new(sanitized).expect("all interior NUL bytes were replaced")
}

fn log_info(msg: &str) {
    let c = to_cstring_lossy(msg);
    // SAFETY: `c` is a valid NUL-terminated CString live for the duration of `atrium_log`.
    unsafe { atrium_log(ATRIUM_LOG_INFO, c.as_ptr()); }
}

fn log_error(msg: &str) {
    let c = to_cstring_lossy(msg);
    // SAFETY: `c` is a valid NUL-terminated CString live for the duration of `atrium_log`.
    unsafe { atrium_log(ATRIUM_LOG_ERROR, c.as_ptr()); }
}

fn main() {
    let status = atrium_init(1, 0);
    if status != atrium::ATRIUM_OK {
        eprintln!("atrium_init failed: {}", status);
        std::process::exit(1);
    }

    // Test harnesses set ATRIUM_PAINT_MAX_MS to cap
    // how long we poll for events. Real use lets the
    // user click the X.
    let max_ms: u64 = clamp_poll_ms(
        std::env::var("ATRIUM_PAINT_MAX_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(60_000),
    );

    let title = to_cstring_lossy("atrium-paint");
    // SAFETY: `title` is a valid NUL-terminated CString live for `atrium_window_open`.
    let id = unsafe { atrium_window_open(title.as_ptr(), 640, 480) };
    if id == ATRIUM_ERR_NO_FRESCO {
        log_error("atrium-paint: $ATRIUM_FRESCO_SOCKET not set; \
                   no Fresco scene server reachable");
        atrium_exit(1);
    }
    if id < 0 {
        log_error(&format!(
            "atrium-paint: window_open failed: code {}", id
        ));
        atrium_exit(2);
    }
    log_info(&format!("atrium-paint: opened window id={}", id));
    let window_id = id as u32;

    // Paint magenta over the whole canvas.
    let r = atrium_window_fill_rect(
        window_id,
        0.0, 0.0, 640.0, 480.0,
        1.0, 0.0, 1.0, 1.0,
    );
    if r != 0 {
        log_error(&format!(
            "atrium-paint: fill_rect failed: code {}", r
        ));
        // Still try to clean up the window.
    } else {
        log_info("atrium-paint: painted initial frame (magenta)");
    }

    // Event loop. Exit on CLOSE_REQUESTED or deadline.
    let deadline = Instant::now() + Duration::from_millis(max_ms);
    let mut closed = false;
    while Instant::now() < deadline {
        let mut ev = AtriumWindowEvent {
            kind: 0, _pad: 0, window_id: 0, arg1: 0, arg2: 0,
        };
        // SAFETY: `&mut ev` points to a valid writable `AtriumWindowEvent`.
        let rc = unsafe { atrium_window_poll_event(&mut ev) };
        match rc {
            1 => {
                log_info(&format!(
                    "atrium-paint: event kind=0x{:04x} window={} arg1={} arg2={}",
                    ev.kind, ev.window_id, ev.arg1, ev.arg2,
                ));
                if is_close_event_for_window(ev.kind, ev.window_id, window_id) {
                    closed = true;
                    break;
                }
            }
            0 => {
                std::thread::sleep(Duration::from_millis(16));
            }
            _ => {
                log_error(&format!("atrium-paint: poll failed: code {}", rc));
                break;
            }
        }
    }

    if closed {
        log_info("atrium-paint: close requested, tearing down");
    } else {
        log_info(&format!(
            "atrium-paint: poll deadline ({}ms) elapsed, tearing down",
            max_ms,
        ));
    }
    let _ = atrium_window_destroy(window_id);
    atrium_exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_cstring_lossy_handles_interior_nul() {
        let c = to_cstring_lossy("bad\0msg");
        assert_eq!(c.to_str().unwrap(), "bad?msg");
    }
}

#[cfg(test)]
mod w23_tests {
    use super::*;

    #[test]
    fn poll_clamp_cstr_sanitize_and_close_match() {
        assert_eq!(clamp_poll_ms(0), 0);
        assert_eq!(clamp_poll_ms(500), 500);
        assert_eq!(clamp_poll_ms(u64::MAX), MAX_POLL_MS);

        let mut out = [0u8; 8];
        let n = sanitize_cstr_bytes(b"a\0b\0c", &mut out);
        assert_eq!(n, 5);
        assert_eq!(&out[..n], b"a?b?c");

        assert!(is_close_event_for_window(ATRIUM_EV_WINDOW_CLOSE_REQUESTED, 7, 7));
        assert!(!is_close_event_for_window(ATRIUM_EV_WINDOW_CLOSE_REQUESTED, 8, 7));
        assert!(!is_close_event_for_window(ATRIUM_EV_WINDOW_CLOSE_REQUESTED ^ 1, 7, 7));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_clamp_poll_ms() {
        let ms: u64 = kani::any();
        let c = clamp_poll_ms(ms);
        assert!(c <= MAX_POLL_MS);
        assert_eq!(c, if ms > MAX_POLL_MS { MAX_POLL_MS } else { ms });
    }

    #[kani::proof]
    #[kani::unwind(18)]
    fn verify_sanitize_cstr_bytes_no_nul() {
        let input: [u8; 16] = kani::any();
        let in_len: usize = kani::any();
        let out_len: usize = kani::any();
        kani::assume(in_len <= 16 && out_len <= 16);
        let mut out = [0u8; 16];
        let written = sanitize_cstr_bytes(&input[..in_len], &mut out[..out_len]);
        assert!(written <= in_len && written <= out_len);
        if written > 0 {
            let idx: usize = kani::any();
            kani::assume(idx < written);
            assert_ne!(out[idx], 0);
        }
    }

    #[kani::proof]
    fn verify_is_close_event_for_window() {
        let kind: u16 = kani::any();
        let ev_wid: u32 = kani::any();
        let target: u32 = kani::any();
        assert_eq!(
            is_close_event_for_window(kind, ev_wid, target),
            kind == ATRIUM_EV_WINDOW_CLOSE_REQUESTED && ev_wid == target
        );
    }
}
