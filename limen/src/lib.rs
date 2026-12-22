//! Limen, the cross-jail embed broker ([docs/spec/limen.md]).
//!
//! - [`catalogue`]: the roles, their providers and slot kinds (§2).
//! - [`proto`]: limend's wire (CLASS_LIMEN).
//! - [`daemon`]: limend itself, over traits for frescod and the launcher so
//!   it can be tested without either.
//! - [`client`]: the parent's and the child's ends.
//! - [`audio`]: choragusd's attribution tickets for embedded players.
//! - [`manifests`]: `embeds` and `[roles] implements` from installed manifests.
//! - [`fdpass`]: the checks on a descriptor a parent passes with a message.
//! - one module per role's messages: [`credential`], [`doc_viewer`], [`editor_ext`] (Artifex plugins), [`media_player`], [`picker`], [`print`],
//!   [`share`] (the share sheet) and [`share_target`].

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod audio;
pub mod catalogue;
pub mod client;
pub mod contacts;
pub mod credential;
pub mod daemon;
pub mod doc_viewer;
pub mod editor_ext;
pub mod fdpass;
pub mod fresco;
pub mod launch;
pub mod manifests;
pub mod media_player;
pub mod pdf_viewer;
pub mod picker;
pub mod smime_provision;
pub mod print;
pub mod proto;
pub mod share;
pub mod share_target;
pub mod web_island;
pub mod sign_in;

/// One `start-trace` line for the island Start trace (navigator-islands.md
/// "I5 Start trace"): CLOCK_MONOTONIC microseconds, so lines from limend,
/// portcullisd, jaild and navigatord line up on one clock.
pub fn start_trace(who: &str, stage: &str, tag: &str) {
    start_trace_at(who, stage, monotonic_us(), tag)
}

/// [`start_trace`] for a moment taken earlier with [`monotonic_us`].
pub fn start_trace_at(who: &str, stage: &str, us: u64, tag: &str) {
    eprintln!("start-trace {who} {stage} mono_us={us} pid={} {tag}", std::process::id());
}

/// CLOCK_MONOTONIC in microseconds: one clock for every process and jail.
pub fn monotonic_us() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `clock_gettime` writes the valid stack `timespec` pointer.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
        return 0;
    }
    let sec = u64::try_from(ts.tv_sec).unwrap_or(0);
    let nsec = u64::try_from(ts.tv_nsec).unwrap_or(0);
    sec.saturating_mul(1_000_000).saturating_add(nsec / 1_000)
}

#[cfg(test)]
mod w16_tests {
    use super::*;

    #[test]
    fn rate_limit_place_rect_and_workspace_token_guards() {
        let mut n = catalogue::MAX_MESSAGES_PER_SEC - 1;
        let mut told = false;
        assert_eq!(daemon::step_message_rate(false, &mut n, &mut told), (true, false));
        assert_eq!(daemon::step_message_rate(false, &mut n, &mut told), (false, true));
        assert_eq!(daemon::step_message_rate(false, &mut n, &mut told), (false, false));
        n = u32::MAX;
        assert_eq!(daemon::step_message_rate(false, &mut n, &mut told), (false, false));
        assert_eq!(n, u32::MAX);
        assert_eq!(daemon::step_message_rate(true, &mut n, &mut told), (true, false));
        assert_eq!(n, 1);

        assert!(daemon::valid_place_rect(None));
        assert!(daemon::valid_place_rect(Some([0.0, 10.0, 100.0, 50.0])));
        assert!(!daemon::valid_place_rect(Some([0.0, 0.0, 0.0, 50.0])));
        assert!(!daemon::valid_place_rect(Some([f32::NAN, 0.0, 10.0, 10.0])));
        assert!(!daemon::valid_place_rect(Some([0.0, 0.0, f32::INFINITY, 10.0])));

        assert!(daemon::plausible_workspace_bytes(b"work-1"));
        assert!(!daemon::plausible_workspace_bytes(b""));
        assert!(!daemon::plausible_workspace_bytes(b"-bad"));
        assert!(!daemon::plausible_workspace_bytes(b"Bad"));
        assert!(!daemon::plausible_workspace_bytes(&[b'a'; 33]));
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn prove_step_message_rate_bounded_and_tells_once() {
        let reset: bool = kani::any();
        let mut n: u32 = kani::any();
        let mut told: bool = kani::any();
        let was_told = !reset && told;
        let (allow, first_drop) = daemon::step_message_rate(reset, &mut n, &mut told);
        assert!(n >= 1);
        if allow {
            assert!(n <= catalogue::MAX_MESSAGES_PER_SEC);
            assert!(!first_drop);
        } else {
            assert!(n > catalogue::MAX_MESSAGES_PER_SEC);
            assert!(told);
            assert_eq!(first_drop, !was_told);
        }
    }

    #[kani::proof]
    fn prove_valid_place_rect_rejects_nan_inf_and_nonpositive() {
        let is_some: bool = kani::any();
        let rect = if is_some {
            Some([kani::any(), kani::any(), kani::any(), kani::any()])
        } else {
            None
        };
        if daemon::valid_place_rect(rect) {
            if let Some(r) = rect {
                assert!(r[0].is_finite() && r[1].is_finite());
                assert!(r[2].is_finite() && r[3].is_finite());
                assert!(r[2] > 0.0 && r[3] > 0.0);
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_plausible_workspace_bytes_token_safety() {
        assert!(!daemon::plausible_workspace_bytes(&[b'a'; 33]));

        let len: usize = kani::any();
        kani::assume(len <= 8);
        let buf: [u8; 8] = kani::any();
        let w = &buf[..len];
        if daemon::plausible_workspace_bytes(w) {
            assert!(!w.is_empty() && w.len() <= 32);
            assert!(w[0].is_ascii_lowercase() || w[0].is_ascii_digit());
            assert_ne!(w[0], b'-');
            assert_ne!(w[0], b'/');
        }
    }
}
