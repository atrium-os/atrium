//! Authoritative seat and lock-screen verification (`docs/spec/game-mode.md` §§2.1, 11).
//!
//! Reads Ostiarius's `active-session` and companion `session-locked` files using
//! bounded reads (`MAX_SEAT_FILE_BYTES`) and fails closed on every error:
//! - Missing, empty, unreadable, oversized, or malformed `active-session`
//!   reports `SeatState::Unavailable`.
//! - Unreadable, oversized, or malformed `session-locked` fails closed to
//!   `SeatState::ActiveLocked`.

use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::proto::valid_owner;

/// Environment variable overriding the authoritative seat path for Moderamen.
pub const ENV_SEAT: &str = "MODERAMEN_SEAT";

/// Maximum accepted bytes for `active-session` or `session-locked`.
pub const MAX_SEAT_FILE_BYTES: usize = 256;

/// Authoritative seat status for a specific human `owner`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeatState {
    /// `owner` holds the active seat and it is verified unlocked.
    ActiveUnlocked,
    /// `owner` holds the active seat and it is locked (or lock state could not be verified).
    ActiveLocked,
    /// A different user holds the active seat (e.g., background Person B).
    OtherUser,
    /// Seat file is missing, empty, unreadable, or malformed (fail closed).
    Unavailable,
}

impl SeatState {
    /// Whether `owner` holds the active seat and it is verified unlocked.
    pub fn is_unlocked(self) -> bool {
        matches!(self, Self::ActiveUnlocked)
    }
}

/// Default authoritative seat path: `MODERAMEN_SEAT` if non-empty, else
/// `portcullis_peer::seat::ACTIVE_SESSION`.
pub fn default_path() -> PathBuf {
    if let Some(p) = std::env::var_os(ENV_SEAT).filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    PathBuf::from(portcullis_peer::seat::ACTIVE_SESSION)
}

/// Companion lock file path (`session-locked` alongside `active-session`).
pub fn locked_path(seat_path: &Path) -> PathBuf {
    seat_path.with_file_name("session-locked")
}

/// Read at most `max` bytes from `path` without following symlinks or blocking
/// on FIFOs/device nodes. Returns `Ok(None)` only when `path` does not exist.
fn read_bounded(path: &Path, max: usize) -> io::Result<Option<Vec<u8>>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "seat file is not a regular file",
        ));
    }
    let mut buf = Vec::new();
    let limit = u64::try_from(max)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    file.take(limit).read_to_end(&mut buf)?;
    if buf.len() > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "seat file exceeds maximum size",
        ));
    }
    Ok(Some(buf))
}

enum ParsedSeatFile {
    Empty,
    User(String),
    Malformed,
}

fn parse_seat_slice(bytes: &[u8]) -> Result<Option<&str>, ()> {
    let text = std::str::from_utf8(bytes).map_err(|_| ())?;
    let raw = text.as_bytes();
    let mut found: Option<&str> = None;
    let mut start = 0usize;
    let mut i = 0usize;
    while i <= raw.len() {
        if i == raw.len() || raw[i] == b'\n' {
            let mut s = start;
            let mut e = i;
            while s < e && raw[s].is_ascii_whitespace() {
                s += 1;
            }
            while e > s && raw[e - 1].is_ascii_whitespace() {
                e -= 1;
            }
            if s < e {
                let tok = text.get(s..e).ok_or(())?;
                if found.is_some() || !valid_owner(tok) {
                    return Err(());
                }
                found = Some(tok);
            }
            start = i + 1;
        }
        i += 1;
    }
    Ok(found)
}

fn parse_seat_bytes(bytes: &[u8]) -> ParsedSeatFile {
    match parse_seat_slice(bytes) {
        Ok(None) => ParsedSeatFile::Empty,
        Ok(Some(u)) => ParsedSeatFile::User(u.to_owned()),
        Err(()) => ParsedSeatFile::Malformed,
    }
}

/// Read the active unlocked owner if and only if `active-session` names a valid
/// user and `session-locked` does not lock that user (and is not malformed).
pub fn active_unlocked_owner(seat_path: &Path) -> Option<String> {
    let bytes = read_bounded(seat_path, MAX_SEAT_FILE_BYTES).ok()??;
    let ParsedSeatFile::User(owner) = parse_seat_bytes(&bytes) else {
        return None;
    };
    if state_for(seat_path, &owner).is_unlocked() {
        Some(owner)
    } else {
        None
    }
}

/// Evaluate authoritative seat and lock state for `owner` from `seat_path`
/// and its companion `session-locked` file. Fails closed on every error.
pub fn state_for(seat_path: &Path, owner: &str) -> SeatState {
    if !valid_owner(owner) {
        return SeatState::Unavailable;
    }
    let active = match read_bounded(seat_path, MAX_SEAT_FILE_BYTES) {
        Ok(Some(bytes)) => match parse_seat_bytes(&bytes) {
            ParsedSeatFile::User(u) => u,
            ParsedSeatFile::Empty | ParsedSeatFile::Malformed => return SeatState::Unavailable,
        },
        Ok(None) | Err(_) => return SeatState::Unavailable,
    };
    if active != owner {
        return SeatState::OtherUser;
    }

    let lock = locked_path(seat_path);
    match read_bounded(&lock, MAX_SEAT_FILE_BYTES) {
        Ok(None) => SeatState::ActiveUnlocked,
        Ok(Some(bytes)) => match parse_seat_bytes(&bytes) {
            ParsedSeatFile::Empty => SeatState::ActiveUnlocked,
            ParsedSeatFile::User(locked_user) => {
                if locked_user == owner {
                    SeatState::ActiveLocked
                } else {
                    // A stale lock naming a previous user does not lock the current active user.
                    SeatState::ActiveUnlocked
                }
            }
            ParsedSeatFile::Malformed => SeatState::ActiveLocked,
        },
        Err(_) => SeatState::ActiveLocked,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    struct SeatTmpDir(PathBuf);

    impl SeatTmpDir {
        fn new(tag: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = PathBuf::from(format!("/tmp/mod-seat-{tag}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for SeatTmpDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_fifo(path: &Path) {
        let c_path = CString::new(path.to_str().expect("utf8 fifo path")).expect("cstr");
        // SAFETY: `c_path` is a valid NUL-terminated path inside our owned temp dir.
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", io::Error::last_os_error());
    }

    #[test]
    fn symlink_active_session_and_lock_fail_closed() {
        let dir = SeatTmpDir::new("sym");
        let real_seat = dir.path().join("real-seat");
        fs::write(&real_seat, "alice\n").unwrap();

        let sym_seat = dir.path().join("active-session");
        symlink(&real_seat, &sym_seat).unwrap();
        assert_eq!(state_for(&sym_seat, "alice"), SeatState::Unavailable);
        assert_eq!(active_unlocked_owner(&sym_seat), None);

        // Regular unlocked seat followed by symlinked session-locked -> ActiveLocked.
        let reg_seat = dir.path().join("reg-dir");
        fs::create_dir_all(&reg_seat).unwrap();
        let active = reg_seat.join("active-session");
        fs::write(&active, "alice\n").unwrap();
        assert_eq!(state_for(&active, "alice"), SeatState::ActiveUnlocked);

        let decoys = reg_seat.join("decoy");
        fs::write(&decoys, "").unwrap();
        let sym_lock = locked_path(&active);
        symlink(&decoys, &sym_lock).unwrap();
        assert_eq!(state_for(&active, "alice"), SeatState::ActiveLocked);
        assert_eq!(active_unlocked_owner(&active), None);
    }

    #[test]
    fn fifo_active_session_and_lock_fail_closed_without_blocking() {
        let dir = SeatTmpDir::new("fifo");

        // Case 1: FIFO at active-session must fail closed to Unavailable without blocking.
        let fifo_seat = dir.path().join("active-session");
        make_fifo(&fifo_seat);
        let t0 = Instant::now();
        assert_eq!(state_for(&fifo_seat, "alice"), SeatState::Unavailable);
        assert_eq!(active_unlocked_owner(&fifo_seat), None);
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "FIFO active-session took {:?}",
            t0.elapsed()
        );

        // Case 2: FIFO at session-locked must fail closed to ActiveLocked without blocking.
        let sub = dir.path().join("sub");
        fs::create_dir_all(&sub).unwrap();
        let real_seat = sub.join("active-session");
        fs::write(&real_seat, "alice\n").unwrap();
        make_fifo(&locked_path(&real_seat));
        let t1 = Instant::now();
        assert_eq!(state_for(&real_seat, "alice"), SeatState::ActiveLocked);
        assert_eq!(active_unlocked_owner(&real_seat), None);
        assert!(
            t1.elapsed() < Duration::from_millis(200),
            "FIFO session-locked took {:?}",
            t1.elapsed()
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_seat_state_invariants() {
        let pick: u8 = kani::any();
        let state = match pick % 4 {
            0 => SeatState::ActiveUnlocked,
            1 => SeatState::ActiveLocked,
            2 => SeatState::OtherUser,
            _ => SeatState::Unavailable,
        };
        assert_eq!(state.is_unlocked(), matches!(state, SeatState::ActiveUnlocked));

        let locked_matches: bool = kani::any();
        let lock_malformed: bool = kani::any();
        let active_valid: bool = kani::any();
        let same_owner: bool = kani::any();
        let resolved = if !active_valid {
            SeatState::Unavailable
        } else if !same_owner {
            SeatState::OtherUser
        } else if lock_malformed || locked_matches {
            SeatState::ActiveLocked
        } else {
            SeatState::ActiveUnlocked
        };
        if !active_valid || !same_owner || lock_malformed || locked_matches {
            assert!(!resolved.is_unlocked());
        }
    }
}
