//! Cooperative Game Mode maintenance deferral with a hard 24 h security cap
//! (`docs/spec/game-mode.md` §8.3).
//!
//! Queries `moderamend-status.sock` fail-open (missing socket, `ECONNREFUSED`,
//! `EOF`, timeout, oversized frame `> 16 KiB`, or malformed JSON = inactive).
//! Interactive updates (`unattended = false`) never defer. Unattended
//! background staging/apply defers while Game Mode is active up to a hard
//! **`24 h` (`86_400 s`)** maximum deferral cap so a permanently open game can
//! never delay security or OS updates indefinitely.

use std::io::Read;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(not(gm_standalone))]
use crate::status::{OrchestratorState, StatusError};

/// Default read-only status socket exposed by `moderamend`.
pub const DEFAULT_MODERAMEN_STATUS_SOCK: &str =
    "/var/run/atrium/moderamen-status/moderamend-status.sock";
/// Maximum accepted payload size from `moderamend-status.sock` (16 KiB).
pub const MAX_STATUS_FRAME_BYTES: usize = 16 * 1024;
/// Short read timeout for fail-open status socket checks.
pub const STATUS_QUERY_TIMEOUT: Duration = Duration::from_millis(100);
/// Hard maximum deferral duration (`24 h` = `86_400 s`).
pub const MAX_DEFERRAL_CAP_SECS: u64 = 86_400;

/// Classification of an update operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateKind {
    Standard,
    Security,
}

/// Why an update was allowed to proceed immediately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProceedReason {
    InteractiveImmediate,
    GameModeInactive,
    Cap24hReached { elapsed_secs: u64 },
}

/// Outcome of checking cooperative Game Mode deferral.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferralDecision {
    Proceed(ProceedReason),
    Defer {
        first_deferred_unix_s: u64,
        remaining_secs: u64,
        kind: UpdateKind,
    },
}

/// Path to `moderamend-status.sock`, honoring `$MODERAMEN_STATUS_SOCK` if non-empty.
pub fn status_socket_path() -> PathBuf {
    match std::env::var_os("MODERAMEN_STATUS_SOCK") {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => PathBuf::from(DEFAULT_MODERAMEN_STATUS_SOCK),
    }
}

/// Current UNIX timestamp in seconds (0 if system clock predates epoch).
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn skip_ws(b: &[u8], i: &mut usize) {
    while *i < b.len() && b[*i].is_ascii_whitespace() {
        *i += 1;
    }
}

fn read_json_str(b: &[u8], i: &mut usize) -> Option<String> {
    if *i >= b.len() || b[*i] != b'"' {
        return None;
    }
    *i += 1;
    let mut out = String::new();
    while *i < b.len() {
        let ch = b[*i];
        *i += 1;
        if ch == b'"' {
            return Some(out);
        }
        if ch == b'\\' {
            let esc = *b.get(*i)?;
            *i += 1;
            match esc {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                _ => return None,
            }
        } else if ch < 0x20 {
            return None;
        } else {
            out.push(ch as char);
        }
    }
    None
}

fn skip_json_val(b: &[u8], i: &mut usize, depth: usize) -> Option<()> {
    if depth > 16 {
        return None;
    }
    skip_ws(b, i);
    let first = *b.get(*i)?;
    match first {
        b'"' => {
            let _ = read_json_str(b, i)?;
            Some(())
        }
        b'{' | b'[' => {
            let close = if first == b'{' { b'}' } else { b']' };
            *i += 1;
            skip_ws(b, i);
            if b.get(*i) == Some(&close) {
                *i += 1;
                return Some(());
            }
            loop {
                if first == b'{' {
                    skip_ws(b, i);
                    let _ = read_json_str(b, i)?;
                    skip_ws(b, i);
                    if b.get(*i) != Some(&b':') {
                        return None;
                    }
                    *i += 1;
                }
                skip_json_val(b, i, depth + 1)?;
                skip_ws(b, i);
                if b.get(*i) == Some(&b',') {
                    *i += 1;
                } else if b.get(*i) == Some(&close) {
                    *i += 1;
                    return Some(());
                } else {
                    return None;
                }
            }
        }
        b't' => {
            b.get(*i..*i + 4).filter(|s| *s == b"true")?;
            *i += 4;
            Some(())
        }
        b'f' => {
            b.get(*i..*i + 5).filter(|s| *s == b"false")?;
            *i += 5;
            Some(())
        }
        b'n' => {
            b.get(*i..*i + 4).filter(|s| *s == b"null")?;
            *i += 4;
            Some(())
        }
        b'-' | b'0'..=b'9' => {
            if b[*i] == b'-' {
                *i += 1;
            }
            let start = *i;
            while *i < b.len() && matches!(b[*i], b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-') {
                *i += 1;
            }
            if *i == start { None } else { Some(()) }
        }
        _ => None,
    }
}

/// Bounded zero-dependency top-level `"active"` parser for `moderamend-status.sock`.
pub fn parse_status_active_json(bytes: &[u8]) -> Option<bool> {
    if bytes.is_empty() || bytes.len() > MAX_STATUS_FRAME_BYTES {
        return None;
    }
    let _ = std::str::from_utf8(bytes).ok()?;
    let mut i = 0;
    skip_ws(bytes, &mut i);
    if bytes.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    skip_ws(bytes, &mut i);
    if bytes.get(i) == Some(&b'}') {
        return None;
    }
    let mut active: Option<bool> = None;
    loop {
        skip_ws(bytes, &mut i);
        let key = read_json_str(bytes, &mut i)?;
        skip_ws(bytes, &mut i);
        if bytes.get(i) != Some(&b':') {
            return None;
        }
        i += 1;
        skip_ws(bytes, &mut i);
        if key == "active" {
            if bytes.get(i..i + 4) == Some(b"true") {
                active = Some(true);
                i += 4;
            } else if bytes.get(i..i + 5) == Some(b"false") {
                active = Some(false);
                i += 5;
            } else {
                return None;
            }
        } else {
            skip_json_val(bytes, &mut i, 0)?;
        }
        skip_ws(bytes, &mut i);
        if bytes.get(i) == Some(&b',') {
            i += 1;
        } else if bytes.get(i) == Some(&b'}') {
            i += 1;
            break;
        } else {
            return None;
        }
    }
    skip_ws(bytes, &mut i);
    if i != bytes.len() {
        return None;
    }
    active
}

/// Fail-open query against `moderamend-status.sock` (`EOF`/`ECONNREFUSED`/malformed -> `false`).
pub fn query_game_mode_active_at(sock: &Path, timeout: Duration) -> bool {
    let Ok(mut stream) = UnixStream::connect(sock) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let mut hdr = [0u8; 4];
    if stream.read_exact(&mut hdr).is_err() {
        return false;
    }
    let len = u32::from_le_bytes(hdr) as usize;
    if len == 0 || len > MAX_STATUS_FRAME_BYTES {
        return false;
    }
    let mut body = vec![0u8; len];
    if stream.read_exact(&mut body).is_err() {
        return false;
    }
    parse_status_active_json(&body).unwrap_or(false)
}

/// Pure policy evaluation for unattended background update deferral with hard 24 h cap.
pub fn evaluate_deferral_policy(
    game_mode_active: bool,
    now_unix_s: u64,
    kind: UpdateKind,
    unattended: bool,
    deferred_since_unix_s: Option<u64>,
) -> DeferralDecision {
    if !unattended {
        return DeferralDecision::Proceed(ProceedReason::InteractiveImmediate);
    }
    if !game_mode_active {
        return DeferralDecision::Proceed(ProceedReason::GameModeInactive);
    }
    let first = deferred_since_unix_s.unwrap_or(now_unix_s).min(now_unix_s);
    let elapsed = now_unix_s.saturating_sub(first);
    if elapsed >= MAX_DEFERRAL_CAP_SECS {
        return DeferralDecision::Proceed(ProceedReason::Cap24hReached {
            elapsed_secs: elapsed,
        });
    }
    DeferralDecision::Defer {
        first_deferred_unix_s: first,
        remaining_secs: MAX_DEFERRAL_CAP_SECS - elapsed,
        kind,
    }
}

/// Evaluate Game Mode deferral via `sock`, updating `deferred_since_unix_s` in memory.
pub fn evaluate_and_update_deferral(
    deferred_since_unix_s: &mut Option<u64>,
    sock: &Path,
    now_unix_s: u64,
    kind: UpdateKind,
    unattended: bool,
) -> (DeferralDecision, bool) {
    let active = if unattended {
        query_game_mode_active_at(sock, STATUS_QUERY_TIMEOUT)
    } else {
        false
    };
    let decision = evaluate_deferral_policy(
        active,
        now_unix_s,
        kind,
        unattended,
        *deferred_since_unix_s,
    );
    let new_since = match decision {
        DeferralDecision::Proceed(_) => None,
        DeferralDecision::Defer {
            first_deferred_unix_s,
            ..
        } => Some(first_deferred_unix_s),
    };
    let changed = *deferred_since_unix_s != new_since;
    *deferred_since_unix_s = new_since;
    (decision, changed)
}

/// Evaluate Game Mode deferral via `sock`, persisting `unattended_deferred_since_unix_s`
/// on `OrchestratorState` (`state_path`) when changed.
#[cfg(not(gm_standalone))]
pub fn check_and_record_deferral(
    state: &mut OrchestratorState,
    state_path: &Path,
    sock: &Path,
    now_unix_s: u64,
    kind: UpdateKind,
    unattended: bool,
) -> Result<DeferralDecision, StatusError> {
    let (decision, changed) = evaluate_and_update_deferral(
        &mut state.unattended_deferred_since_unix_s,
        sock,
        now_unix_s,
        kind,
        unattended,
    );
    if changed {
        state.save_root_only(state_path)?;
    }
    Ok(decision)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(1);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "atrium-liveupd-gm-{label}-{}-{id}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn status_socket_fail_open_on_missing_eof_oversize_and_malformed() {
        let dir = TestDir::new("status");
        let missing = dir.path().join("missing.sock");
        assert!(!query_game_mode_active_at(&missing, STATUS_QUERY_TIMEOUT));

        let sock = dir.path().join("status.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        std::thread::spawn(move || {
            // 1: valid active:true with nested decoy
            let mut c1 = listener.incoming().next().unwrap().unwrap();
            let p1 = br#"{"active":true,"owner":"alice","note":"{\"active\":false}"}"#;
            let _ = c1.write_all(&(p1.len() as u32).to_le_bytes());
            let _ = c1.write_all(p1);
            // 2: valid active:false
            let mut c2 = listener.incoming().next().unwrap().unwrap();
            let p2 = br#"{"active":false}"#;
            let _ = c2.write_all(&(p2.len() as u32).to_le_bytes());
            let _ = c2.write_all(p2);
            // 3: immediate EOF
            drop(listener.incoming().next().unwrap().unwrap());
            // 4: oversized (> 16 KiB)
            let mut c4 = listener.incoming().next().unwrap().unwrap();
            let _ = c4.write_all(&((MAX_STATUS_FRAME_BYTES as u32) + 1).to_le_bytes());
            // 5: malformed JSON
            let mut c5 = listener.incoming().next().unwrap().unwrap();
            let p5 = b"not-json";
            let _ = c5.write_all(&(p5.len() as u32).to_le_bytes());
            let _ = c5.write_all(p5);
            // 6: nested decoy without top-level active
            let mut c6 = listener.incoming().next().unwrap().unwrap();
            let p6 = br#"{"note":"{\"active\":true}","other":1}"#;
            let _ = c6.write_all(&(p6.len() as u32).to_le_bytes());
            let _ = c6.write_all(p6);
        });

        assert!(query_game_mode_active_at(&sock, Duration::from_millis(200)));
        assert!(!query_game_mode_active_at(&sock, Duration::from_millis(200)));
        assert!(!query_game_mode_active_at(&sock, Duration::from_millis(200)));
        assert!(!query_game_mode_active_at(&sock, Duration::from_millis(200)));
        assert!(!query_game_mode_active_at(&sock, Duration::from_millis(200)));
        assert!(!query_game_mode_active_at(&sock, Duration::from_millis(200)));
    }

    #[test]
    fn unattended_deferral_respects_24h_hard_cap_and_transitions_state() {
        let t0 = 1_700_000_000u64;
        // Interactive updates never defer even while Game Mode is active.
        assert_eq!(
            evaluate_deferral_policy(true, t0, UpdateKind::Standard, false, None),
            DeferralDecision::Proceed(ProceedReason::InteractiveImmediate)
        );
        assert_eq!(
            evaluate_deferral_policy(true, t0, UpdateKind::Security, false, None),
            DeferralDecision::Proceed(ProceedReason::InteractiveImmediate)
        );

        // Inactive Game Mode proceeds immediately.
        assert_eq!(
            evaluate_deferral_policy(false, t0, UpdateKind::Security, true, Some(t0 - 100)),
            DeferralDecision::Proceed(ProceedReason::GameModeInactive)
        );

        // Active Game Mode defers within < 24h, then forces proceed at exactly 24h (86400s).
        assert_eq!(
            evaluate_deferral_policy(true, t0, UpdateKind::Security, true, None),
            DeferralDecision::Defer {
                first_deferred_unix_s: t0,
                remaining_secs: MAX_DEFERRAL_CAP_SECS,
                kind: UpdateKind::Security,
            }
        );
        assert_eq!(
            evaluate_deferral_policy(true, t0 + 86_399, UpdateKind::Security, true, Some(t0)),
            DeferralDecision::Defer {
                first_deferred_unix_s: t0,
                remaining_secs: 1,
                kind: UpdateKind::Security,
            }
        );
        assert_eq!(
            evaluate_deferral_policy(true, t0 + MAX_DEFERRAL_CAP_SECS, UpdateKind::Security, true, Some(t0)),
            DeferralDecision::Proceed(ProceedReason::Cap24hReached {
                elapsed_secs: MAX_DEFERRAL_CAP_SECS,
            })
        );

        // End-to-end socket + state transition across 24h boundary.
        let dir = TestDir::new("cap");
        let sock = dir.path().join("gm.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        std::thread::spawn(move || {
            for c in listener.incoming().take(2) {
                let mut c = c.unwrap();
                let p = br#"{"active":true,"owner":"alice"}"#;
                let _ = c.write_all(&(p.len() as u32).to_le_bytes());
                let _ = c.write_all(p);
            }
        });

        let mut since: Option<u64> = None;
        let (d1, changed1) =
            evaluate_and_update_deferral(&mut since, &sock, t0, UpdateKind::Security, true);
        assert!(changed1 && matches!(d1, DeferralDecision::Defer { .. }));
        assert_eq!(since, Some(t0));

        let (d2, changed2) = evaluate_and_update_deferral(
            &mut since,
            &sock,
            t0 + MAX_DEFERRAL_CAP_SECS + 10,
            UpdateKind::Security,
            true,
        );
        assert!(changed2);
        assert_eq!(
            d2,
            DeferralDecision::Proceed(ProceedReason::Cap24hReached {
                elapsed_secs: MAX_DEFERRAL_CAP_SECS + 10
            })
        );
        assert_eq!(since, None);
    }

    #[cfg(not(gm_standalone))]
    #[test]
    fn check_and_record_deferral_persists_state_json() {
        let dir = TestDir::new("persist");
        let sock = dir.path().join("gm.sock");
        let state_path = dir.path().join("liveupd/state.json");
        let listener = UnixListener::bind(&sock).unwrap();
        std::thread::spawn(move || {
            for c in listener.incoming().take(2) {
                let mut c = c.unwrap();
                let p = br#"{"active":true,"owner":"alice"}"#;
                let _ = c.write_all(&(p.len() as u32).to_le_bytes());
                let _ = c.write_all(p);
            }
        });

        let t0 = 1_700_000_000u64;
        let mut st = OrchestratorState::default();
        let d1 = check_and_record_deferral(&mut st, &state_path, &sock, t0, UpdateKind::Security, true).unwrap();
        assert!(matches!(d1, DeferralDecision::Defer { .. }));
        assert_eq!(st.unattended_deferred_since_unix_s, Some(t0));

        let mut reloaded = OrchestratorState::load_bounded(&state_path).unwrap();
        assert_eq!(reloaded.unattended_deferred_since_unix_s, Some(t0));
        let d2 = check_and_record_deferral(
            &mut reloaded,
            &state_path,
            &sock,
            t0 + MAX_DEFERRAL_CAP_SECS + 10,
            UpdateKind::Security,
            true,
        )
        .unwrap();
        assert_eq!(
            d2,
            DeferralDecision::Proceed(ProceedReason::Cap24hReached {
                elapsed_secs: MAX_DEFERRAL_CAP_SECS + 10
            })
        );
        assert_eq!(reloaded.unattended_deferred_since_unix_s, None);
    }

    #[test]
    fn pure_evaluate_deferral_policy_respects_24h_cap_and_json_parser() {
        let t0 = 1_700_000_000u64;
        assert_eq!(
            evaluate_deferral_policy(true, t0, UpdateKind::Security, false, Some(t0 - 10)),
            DeferralDecision::Proceed(ProceedReason::InteractiveImmediate)
        );
        assert_eq!(
            evaluate_deferral_policy(false, t0, UpdateKind::Standard, true, Some(t0 - 10)),
            DeferralDecision::Proceed(ProceedReason::GameModeInactive)
        );
        assert_eq!(
            evaluate_deferral_policy(true, t0, UpdateKind::Security, true, Some(t0 - 100)),
            DeferralDecision::Defer {
                first_deferred_unix_s: t0 - 100,
                remaining_secs: MAX_DEFERRAL_CAP_SECS - 100,
                kind: UpdateKind::Security,
            }
        );
        assert_eq!(
            evaluate_deferral_policy(true, t0, UpdateKind::Standard, true, Some(t0 - MAX_DEFERRAL_CAP_SECS)),
            DeferralDecision::Proceed(ProceedReason::Cap24hReached {
                elapsed_secs: MAX_DEFERRAL_CAP_SECS
            })
        );
        assert_eq!(parse_status_active_json(br#"{"active":true,"pid":42}"#), Some(true));
        assert_eq!(parse_status_active_json(br#"{"active":false}"#), Some(false));
        assert_eq!(parse_status_active_json(br#"{"other":1}"#), None);
    }
}
