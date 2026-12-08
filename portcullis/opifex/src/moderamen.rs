//! Cooperative Game Mode update deferral via `moderamend-status.sock`
//! (`docs/spec/game-mode.md` §§3.3, 12.1).
//!
//! Queries `/var/run/atrium/moderamen-status/moderamend-status.sock`
//! (`MODERAMEN_STATUS_SOCK` override) with a short timeout and strict fail-open
//! semantics: `EOF`, `ECONNREFUSED`, missing socket, timeout, oversize frame, or
//! malformed JSON are treated as Game Mode inactive.
//!
//! Security updates (KLP live patches, OS updates, revoked-key notices, and
//! `updates = "required"` packages) may be deferred at most `24 h` (`86_400 s`).

use std::io::Read;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub const STATUS_SOCK: &str = "/var/run/atrium/moderamen-status/moderamend-status.sock";
pub const MAX_FRAME_BYTES: usize = 16 * 1024;
pub const IO_TIMEOUT: Duration = Duration::from_millis(500);
pub const MAX_SECURITY_DEFERRAL_SECS: u64 = 24 * 60 * 60;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StatusSnapshot {
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub game_jail: Option<(String, u64)>,
    #[serde(default)]
    pub worker_jails: Vec<(String, u64)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeferralDecision {
    /// True while Game Mode is active: defer routine background GC & auto updates.
    pub defer_non_security: bool,
    /// True while Game Mode is active AND total security deferral < 24 h.
    pub defer_security: bool,
    /// Next persisted `Prefs::security_deferred_since` timestamp.
    pub new_security_deferred_since: Option<u64>,
}

pub fn status_sock_path() -> PathBuf {
    match std::env::var("MODERAMEN_STATUS_SOCK") {
        Ok(p) if !p.trim().is_empty() => PathBuf::from(p),
        _ => PathBuf::from(STATUS_SOCK),
    }
}

/// Read one `[u32 LE len][UTF-8 JSON]` status snapshot from `sock`, failing
/// open (`false`) on `ECONNREFUSED`, `ENOENT`, clean `EOF`, timeout, oversize
/// frame, or malformed JSON.
pub fn is_game_mode_active_at(sock: &Path) -> bool {
    let mut stream = match UnixStream::connect(sock) {
        Ok(s) => s,
        Err(_) => return false,
    };
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let mut hdr = [0u8; 4];
    if stream.read_exact(&mut hdr).is_err() {
        return false;
    }
    let len = u32::from_le_bytes(hdr) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return false;
    }
    let mut body = vec![0u8; len];
    if stream.read_exact(&mut body).is_err() {
        return false;
    }
    serde_json::from_slice::<StatusSnapshot>(&body).is_ok_and(|snap| snap.active)
}

/// Query [`status_sock_path`] using [`is_game_mode_active_at`].
pub fn is_game_mode_active() -> bool {
    is_game_mode_active_at(&status_sock_path())
}

/// Compute whether background non-security work and security updates should be
/// deferred right now, enforcing the hard `24 h` max security deferral cap.
pub fn evaluate_deferral(
    game_mode_active: bool,
    security_deferred_since: Option<u64>,
    now_unix: u64,
) -> DeferralDecision {
    if !game_mode_active {
        return DeferralDecision {
            defer_non_security: false,
            defer_security: false,
            new_security_deferred_since: None,
        };
    }
    // Clamp backwards clock jumps (`started > now_unix`) so a clock step can
    // never create an unbounded deferral window.
    let started = security_deferred_since
        .filter(|&t| t > 0 && t <= now_unix)
        .unwrap_or(now_unix);
    let elapsed = now_unix.saturating_sub(started);
    if elapsed >= MAX_SECURITY_DEFERRAL_SECS {
        DeferralDecision {
            defer_non_security: true,
            defer_security: false,
            new_security_deferred_since: Some(started),
        }
    } else {
        DeferralDecision {
            defer_non_security: true,
            defer_security: true,
            new_security_deferred_since: Some(started),
        }
    }
}

/// Query `sock` for Game Mode activity and evaluate whether an unattended
/// background tick should defer non-security and/or security updates, failing
/// open on socket errors and enforcing the hard `24 h` security deferral cap.
pub fn should_defer_unattended_tick(
    sock: &Path,
    security_deferred_since: Option<u64>,
    now_unix: u64,
) -> DeferralDecision {
    let active = is_game_mode_active_at(sock);
    evaluate_deferral(active, security_deferred_since, now_unix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::net::UnixListener;

    fn send_status_frame(sock: &Path, payload: Option<&[u8]>) -> std::thread::JoinHandle<()> {
        let listener = UnixListener::bind(sock).expect("bind status test sock");
        let data = payload.map(|b| b.to_vec());
        std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().expect("accept");
            if let Some(body) = data {
                let len = (body.len() as u32).to_le_bytes();
                let _ = conn.write_all(&len);
                let _ = conn.write_all(&body);
                let _ = conn.flush();
            }
            drop(conn);
        })
    }

    fn temp_dir_case(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("opifex-moderamen-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn socket_fails_open_on_missing_eof_and_bad_frames_and_honors_active() {
        let dir = temp_dir_case("sock");

        // ECONNREFUSED / ENOENT -> inactive (fail open).
        assert!(!is_game_mode_active_at(&dir.join("missing.sock")));

        // Immediate EOF -> inactive (fail open).
        let eof_sock = dir.join("eof.sock");
        let t = send_status_frame(&eof_sock, None);
        assert!(!is_game_mode_active_at(&eof_sock));
        t.join().unwrap();

        // Active = true -> deferred.
        let on_sock = dir.join("on.sock");
        let on_body = br#"{"active":true,"owner":"ada","game_jail":["app-game--0",3],"worker_jails":[]}"#;
        let t = send_status_frame(&on_sock, Some(on_body));
        assert!(is_game_mode_active_at(&on_sock));
        t.join().unwrap();

        // Active = false -> inactive.
        let off_sock = dir.join("off.sock");
        let off_body = br#"{"active":false,"owner":null,"game_jail":null,"worker_jails":[]}"#;
        let t = send_status_frame(&off_sock, Some(off_body));
        assert!(!is_game_mode_active_at(&off_sock));
        t.join().unwrap();

        // Malformed JSON -> inactive (fail open).
        let bad_sock = dir.join("bad.sock");
        let t = send_status_frame(&bad_sock, Some(b"{not-json"));
        assert!(!is_game_mode_active_at(&bad_sock));
        t.join().unwrap();

        // Oversized length prefix -> inactive (fail open).
        let big_sock = dir.join("big.sock");
        let listener = UnixListener::bind(&big_sock).unwrap();
        let t = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let _ = conn.write_all(&((MAX_FRAME_BYTES as u32) + 1).to_le_bytes());
        });
        assert!(!is_game_mode_active_at(&big_sock));
        t.join().unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn security_updates_bypass_deferral_at_24h_cap() {
        let start = 1_700_000_000u64;
        // First activation records start timestamp and defers both.
        let d0 = evaluate_deferral(true, None, start);
        assert!(d0.defer_non_security);
        assert!(d0.defer_security);
        assert_eq!(d0.new_security_deferred_since, Some(start));

        // After 23h 59m, still deferred.
        let d1 = evaluate_deferral(true, d0.new_security_deferred_since, start + MAX_SECURITY_DEFERRAL_SECS - 60);
        assert!(d1.defer_non_security);
        assert!(d1.defer_security);

        // At 24h cap, security updates MUST NOT be deferred while non-security stays deferred.
        let d2 = evaluate_deferral(true, d0.new_security_deferred_since, start + MAX_SECURITY_DEFERRAL_SECS);
        assert!(d2.defer_non_security);
        assert!(!d2.defer_security);

        // Once Game Mode ends, deferral resets cleanly.
        let d3 = evaluate_deferral(false, d0.new_security_deferred_since, start + 100);
        assert!(!d3.defer_non_security);
        assert!(!d3.defer_security);
        assert_eq!(d3.new_security_deferred_since, None);
    }

    #[test]
    fn should_defer_unattended_tick_enforces_24h_cap_and_fails_open() {
        let dir = std::env::temp_dir().join(format!("opifex-moderamen-tick-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let on_sock = dir.join("on1.sock");
        let h_on = send_status_frame(&on_sock, Some(br#"{"active":true}"#));
        let now = 2_000_000;
        let fresh = should_defer_unattended_tick(&on_sock, None, now);
        h_on.join().unwrap();
        assert!(fresh.defer_non_security && fresh.defer_security);
        assert_eq!(fresh.new_security_deferred_since, Some(now));

        let on_cap_sock = dir.join("on2.sock");
        let h_cap = send_status_frame(&on_cap_sock, Some(br#"{"active":true}"#));
        let capped = should_defer_unattended_tick(&on_cap_sock, Some(now - MAX_SECURITY_DEFERRAL_SECS), now);
        h_cap.join().unwrap();
        assert!(capped.defer_non_security && !capped.defer_security);

        let missing = should_defer_unattended_tick(&dir.join("missing.sock"), Some(now - 10), now);
        assert!(!missing.defer_non_security && !missing.defer_security);
        assert_eq!(missing.new_security_deferred_since, None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
