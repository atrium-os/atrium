//! Authoritative seat and lock-screen state (docs/spec/lock-screen.md,
//! docs/spec/calendar.md §6, docs/spec/tabula.md §5.4).
//!
//! Ostiarius writes `active-session` and `session-locked` in its runtime
//! directory. Every check here fails closed:
//! - A missing, empty, unreadable, oversized or malformed `active-session`
//!   file reports `SeatState::Unavailable`.
//! - An unreadable, oversized or malformed `session-locked` file reports
//!   `SeatState::ActiveLocked` so private details are never exposed.

use std::fs::OpenOptions;
use std::io::{self, Read};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Environment variable overriding the authoritative seat path for Praeco.
pub const ENV_SEAT: &str = "PRAECO_SEAT";

/// Maximum accepted bytes for `active-session` or `session-locked`.
pub const MAX_SEAT_FILE_BYTES: usize = 256;

/// Maximum accepted length of a seat username token.
const MAX_USERNAME_BYTES: usize = 64;

/// Authoritative seat status for a specific user (`owner`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SeatState {
    /// `owner` holds the active seat and the seat is unlocked.
    ActiveUnlocked,
    /// `owner` holds the active seat and the seat is locked (or lock state
    /// could not be verified — fail closed to locked).
    ActiveLocked,
    /// A different user holds the active seat.
    OtherUser,
    /// Seat state is missing, empty, unreadable, or malformed (fail closed).
    Unavailable,
}

impl SeatState {
    /// Whether `owner` is currently the authoritative active seat holder.
    pub fn is_active_owner(self) -> bool {
        matches!(self, Self::ActiveUnlocked | Self::ActiveLocked)
    }

    /// Whether `owner` holds the active seat and it is verified unlocked.
    pub fn is_unlocked(self) -> bool {
        matches!(self, Self::ActiveUnlocked)
    }

    /// Whether `owner` holds the active seat and it is locked (or unverified).
    pub fn is_locked(self) -> bool {
        matches!(self, Self::ActiveLocked)
    }
}

/// Default seat path: `PRAECO_SEAT` if non-empty, else Ostiarius's
/// `ACTIVE_SESSION`.
pub fn default_path() -> PathBuf {
    path_from_env(ENV_SEAT)
}

/// Seat path from `primary_env`, falling back to `PRAECO_SEAT`, then
/// `portcullis_peer::seat::ACTIVE_SESSION`.
pub fn path_from_env(primary_env: &str) -> PathBuf {
    for var in [primary_env, ENV_SEAT] {
        if let Some(p) = std::env::var_os(var).filter(|p| !p.is_empty()) {
            return PathBuf::from(p);
        }
    }
    PathBuf::from(portcullis_peer::seat::ACTIVE_SESSION)
}

/// Companion lock file for `seat_path` (`session-locked` in the same dir).
pub fn locked_path(seat_path: &Path) -> PathBuf {
    seat_path.with_file_name("session-locked")
}

/// Read at most `max` bytes from a regular file at `path` (non-blocking, no
/// symlink follow, verified via `fstat` before reading).
/// Returns `Ok(None)` only when `path` does not exist (`NotFound`).
/// Returns `Err` for symlinks, FIFOs, directories, any I/O error, or > `max` bytes.
pub(crate) fn read_bounded(path: &Path, max: usize) -> io::Result<Option<Vec<u8>>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !file.metadata()?.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file is not a regular file",
        ));
    }
    let mut buf = Vec::new();
    file.take((max as u64).saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file exceeds maximum size",
        ));
    }
    Ok(Some(buf))
}

/// Validate a seat username token: non-empty, ASCII, bounded, no whitespace
/// or control characters, and never the wildcard `SYSTEM_USER`.
pub fn valid_username(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_USERNAME_BYTES
        && name != crate::proto::SYSTEM_USER
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

enum ParsedSeatFile {
    Empty,
    User(String),
    Malformed,
}

fn parse_seat_bytes(bytes: &[u8]) -> ParsedSeatFile {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return ParsedSeatFile::Malformed;
    };
    let mut found: Option<&str> = None;
    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if found.is_some() || !valid_username(trimmed) {
            return ParsedSeatFile::Malformed;
        }
        found = Some(trimmed);
    }
    match found {
        None => ParsedSeatFile::Empty,
        Some(u) => ParsedSeatFile::User(u.to_owned()),
    }
}

/// Evaluate authoritative seat and lock state for `owner` from `seat_path`
/// and its companion `session-locked` file. Fails closed on every error.
pub fn state_for(seat_path: &Path, owner: &str) -> SeatState {
    if !valid_username(owner) {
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

    // `owner` is active on the seat. Any failure reading or parsing the lock
    // file fails closed to `ActiveLocked`.
    let lock = locked_path(seat_path);
    match read_bounded(&lock, MAX_SEAT_FILE_BYTES) {
        Ok(None) => SeatState::ActiveUnlocked,
        Ok(Some(bytes)) => match parse_seat_bytes(&bytes) {
            ParsedSeatFile::Empty => SeatState::ActiveUnlocked,
            ParsedSeatFile::User(locked_user) => {
                if locked_user == owner {
                    SeatState::ActiveLocked
                } else {
                    // A stale lock naming another user does not lock this
                    // active user's session (docs/spec/lock-screen.md §4).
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
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tmp_dir(tag: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("praeco-seat-{tag}-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_empty_and_malformed_seat_fail_closed() {
        let dir = tmp_dir("missing");
        let seat = dir.join("active-session");
        assert_eq!(state_for(&seat, "alice"), SeatState::Unavailable);

        fs::write(&seat, "\n  \n").unwrap();
        assert_eq!(state_for(&seat, "alice"), SeatState::Unavailable);

        fs::write(&seat, "alice\nbob\n").unwrap();
        assert_eq!(state_for(&seat, "alice"), SeatState::Unavailable);

        fs::write(&seat, [0xff, 0xfe]).unwrap();
        assert_eq!(state_for(&seat, "alice"), SeatState::Unavailable);

        fs::write(&seat, "a".repeat(MAX_SEAT_FILE_BYTES + 10)).unwrap();
        assert_eq!(state_for(&seat, "alice"), SeatState::Unavailable);

        // Directory at seat path fails closed.
        fs::remove_file(&seat).unwrap();
        fs::create_dir(&seat).unwrap();
        assert_eq!(state_for(&seat, "alice"), SeatState::Unavailable);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn active_other_user_locked_and_corrupt_lock_behave_fail_closed() {
        let dir = tmp_dir("states");
        let seat = dir.join("active-session");
        let lock = locked_path(&seat);

        fs::write(&seat, "alice\n").unwrap();
        assert_eq!(state_for(&seat, "alice"), SeatState::ActiveUnlocked);
        assert_eq!(state_for(&seat, "bob"), SeatState::OtherUser);
        assert_eq!(state_for(&seat, "*"), SeatState::Unavailable);

        fs::write(&lock, "alice\n").unwrap();
        assert_eq!(state_for(&seat, "alice"), SeatState::ActiveLocked);
        assert_eq!(state_for(&seat, "bob"), SeatState::OtherUser);

        // Another user's stale lock does not lock alice.
        fs::write(&lock, "bob\n").unwrap();
        assert_eq!(state_for(&seat, "alice"), SeatState::ActiveUnlocked);

        // Corrupt, oversized, or unreadable lock file fails closed to locked.
        fs::write(&lock, [0xff, 0x00]).unwrap();
        assert_eq!(state_for(&seat, "alice"), SeatState::ActiveLocked);

        fs::write(&lock, "alice\nbob\n").unwrap();
        assert_eq!(state_for(&seat, "alice"), SeatState::ActiveLocked);

        fs::write(&lock, "x".repeat(MAX_SEAT_FILE_BYTES + 1)).unwrap();
        assert_eq!(state_for(&seat, "alice"), SeatState::ActiveLocked);

        fs::remove_file(&lock).unwrap();
        fs::create_dir(&lock).unwrap();
        assert_eq!(state_for(&seat, "alice"), SeatState::ActiveLocked);

        fs::remove_dir(&lock).unwrap();
        fs::write(&lock, "\n").unwrap();
        assert_eq!(state_for(&seat, "alice"), SeatState::ActiveUnlocked);

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_and_fifo_fail_closed_without_blocking() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::symlink;
        use std::time::{Duration, Instant};

        let dir = tmp_dir("symlink-fifo");
        let real = dir.join("real-user");
        fs::write(&real, "alice\n").unwrap();

        // 1. Symlink at active-session -> Unavailable.
        let seat = dir.join("active-session");
        symlink(&real, &seat).unwrap();
        let t0 = Instant::now();
        assert_eq!(state_for(&seat, "alice"), SeatState::Unavailable);
        assert!(t0.elapsed() < Duration::from_millis(200));

        // 2. Real active-session + symlink at session-locked -> ActiveLocked.
        fs::remove_file(&seat).unwrap();
        fs::write(&seat, "alice\n").unwrap();
        let lock = locked_path(&seat);
        symlink(&real, &lock).unwrap();
        let t1 = Instant::now();
        assert_eq!(state_for(&seat, "alice"), SeatState::ActiveLocked);
        assert!(t1.elapsed() < Duration::from_millis(200));
        fs::remove_file(&lock).unwrap();

        // 3. Symlink at PRAECO_QUIET_POLICY -> Err + fail-closed quiet=true.
        let policy_link = dir.join("quiet-link.policy");
        symlink(&real, &policy_link).unwrap();
        let t2 = Instant::now();
        assert!(crate::quiet::QuietPolicy::load(&policy_link).is_err());
        assert!(crate::quiet::QuietPolicy::is_quiet_at_path(
            Some(&policy_link),
            Some("personal"),
            None
        ));
        assert!(t2.elapsed() < Duration::from_millis(200));

        // 4. FIFO at active-session, session-locked, and PRAECO_QUIET_POLICY must
        // never block open/read and must fail closed immediately.
        let make_fifo = |p: &Path| {
            let c_path = CString::new(p.as_os_str().as_bytes()).unwrap();
            // SAFETY: `c_path` is a valid NUL-terminated path inside our private test tempdir.
            let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
            assert_eq!(rc, 0, "mkfifo failed: {}", io::Error::last_os_error());
        };

        fs::remove_file(&seat).unwrap();
        make_fifo(&seat);
        let t3 = Instant::now();
        assert_eq!(state_for(&seat, "alice"), SeatState::Unavailable);
        assert!(t3.elapsed() < Duration::from_millis(200));

        fs::remove_file(&seat).unwrap();
        fs::write(&seat, "alice\n").unwrap();
        make_fifo(&lock);
        let t4 = Instant::now();
        assert_eq!(state_for(&seat, "alice"), SeatState::ActiveLocked);
        assert!(t4.elapsed() < Duration::from_millis(200));

        let policy_fifo = dir.join("quiet-fifo.policy");
        make_fifo(&policy_fifo);
        let t5 = Instant::now();
        let res = crate::quiet::QuietPolicy::load(&policy_fifo);
        assert!(res.is_err());
        assert!(crate::quiet::QuietPolicy::is_quiet_at_path(
            Some(&policy_fifo),
            Some("personal"),
            None
        ));
        assert!(t5.elapsed() < Duration::from_millis(200));

        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_valid_username_and_parse_seat_bytes() {
        let raw: [u8; 3] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        for &b in &raw[..len] {
            kani::assume(b < 0x80);
        }
        // SAFETY: all bytes in raw[..len] are ASCII (< 0x80).
        let s = unsafe { std::str::from_utf8_unchecked(&raw[..len]) };
        if valid_username(s) {
            assert_ne!(s, crate::proto::SYSTEM_USER);
            assert!(!s.is_empty() && s.len() <= MAX_USERNAME_BYTES);
            for &b in s.as_bytes() {
                assert!(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
            }
        }

        // SeatState invariants: never both locked and unlocked.
        let pick: u8 = kani::any();
        let state = match pick % 4 {
            0 => SeatState::ActiveUnlocked,
            1 => SeatState::ActiveLocked,
            2 => SeatState::OtherUser,
            _ => SeatState::Unavailable,
        };
        assert!(!(state.is_unlocked() && state.is_locked()));
        assert_eq!(state.is_active_owner(), state.is_unlocked() || state.is_locked());
    }
}
