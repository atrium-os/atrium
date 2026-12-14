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
