//! The limit on passcode guesses (arca.md §4.2): after [`FREE`] wrong ones in
//! a row, a user's store refuses every check for a lockout that doubles each
//! time, from [`FIRST`] up to [`MAX`]. A right one resets it.
//!
//! It counts per store and not per caller, here and not in Ostiarius, so that
//! whoever holds Vestibulum's or Ostiarius's uid is held to it too. The count is
//! on disk, and is raised before a guess is tried: neither a restart nor a kill
//! in the middle of a check gives a free one. No wall clock is trusted. After a
//! restart the lockout that belongs to the count runs again in full.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

pub const FREE: u32 = 5;
pub const FIRST: Duration = Duration::from_secs(60);
pub const MAX: Duration = Duration::from_secs(3600);
const FILE: &str = "guesses";

/// How long the store stays shut after the `count`th wrong passcode in a row.
pub fn lockout(count: u32) -> Duration {
    match count.checked_sub(FREE) {
        None => Duration::ZERO,
        Some(n) => FIRST.saturating_mul(1 << n.min(16)).min(MAX),
    }
}

#[derive(Clone, Copy)]
struct Seen {
    count: u32,
    last: Instant,
}

#[derive(Default)]
pub struct Guesses {
    seen: HashMap<String, Seen>,
}

impl Guesses {
    /// Before a passcode of `user`'s is tried: counts it as wrong, or answers
    /// how long the store still refuses. `dir` is the store's directory.
    pub fn begin(&mut self, user: &str, dir: &Path, now: Instant) -> Result<(), Duration> {
        let s = *self.seen.entry(user.to_string()).or_insert_with(|| Seen { count: load(dir), last: now });
        let left = lockout(s.count).saturating_sub(now.saturating_duration_since(s.last));
        if !left.is_zero() {
            return Err(left);
        }
        self.set(user, dir, s.count.saturating_add(1), now);
        Ok(())
    }

    /// The passcode was right.
    pub fn right(&mut self, user: &str, dir: &Path, now: Instant) {
        self.set(user, dir, 0, now);
    }

    /// Nothing was learned about the passcode (a fault, or the TPM refused to
    /// look): take back what [`begin`](Self::begin) counted.
    pub fn untried(&mut self, user: &str, dir: &Path) {
        if let Some(s) = self.seen.get(user).copied() {
            self.set(user, dir, s.count.saturating_sub(1), s.last);
        }
    }

    fn set(&mut self, user: &str, dir: &Path, count: u32, last: Instant) {
        self.seen.insert(user.to_string(), Seen { count, last });
        // A disk that takes no writes must not lock its owner out: the count
        // then holds for as long as arcad runs, and it says so.
        let saved = match count {
            0 => match std::fs::remove_file(dir.join(FILE)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(arca_store::Error::Io(e)),
                _ => Ok(()),
            },
            n => crate::tpm::write_private_atomic(&dir.join(FILE), &n.to_le_bytes()),
        };
        if let Err(e) = saved {
            eprintln!("arcad: the count of wrong passcodes for {user} is not saved: {e:?}");
        }
    }
}

/// The count on disk. A record that can't be read or isn't one counts as the
/// longest lockout, which still ends.
fn load(dir: &Path) -> u32 {
    match std::fs::read(dir.join(FILE)) {
        Ok(b) => b.try_into().map(u32::from_le_bytes).unwrap_or(FREE + 16),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(_) => FREE + 16,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_are_free_then_the_wait_doubles_to_an_hour() {
        let d = tempfile::tempdir().unwrap();
        let mut g = Guesses::default();
        let mut now = Instant::now();
        for _ in 0..FREE {
            assert_eq!(g.begin("alice", d.path(), now), Ok(()));
        }
        for secs in [60, 120, 240, 480, 960, 1920, 3600, 3600] {
            assert_eq!(g.begin("alice", d.path(), now), Err(Duration::from_secs(secs)));
            now += Duration::from_secs(secs - 1);
            assert_eq!(g.begin("alice", d.path(), now), Err(Duration::from_secs(1)));
            now += Duration::from_secs(1);
            assert_eq!(g.begin("alice", d.path(), now), Ok(()));
        }
        g.right("alice", d.path(), now);
        for _ in 0..FREE {
            assert_eq!(g.begin("alice", d.path(), now), Ok(()));
        }
        assert!(g.begin("alice", d.path(), now).is_err());
    }

    #[test]
    fn a_restart_gives_no_free_guess() {
        let d = tempfile::tempdir().unwrap();
        let now = Instant::now();
        // Killed in the middle of each check: only `begin` ran.
        for _ in 0..FREE {
            assert_eq!(Guesses::default().begin("alice", d.path(), now), Ok(()));
        }
        assert_eq!(Guesses::default().begin("alice", d.path(), now), Err(FIRST));
        std::fs::write(d.path().join(FILE), b"torn").unwrap();
        assert!(Guesses::default().begin("alice", d.path(), now).is_err());
        std::fs::write(d.path().join(FILE), b"x").unwrap();
        assert_eq!(Guesses::default().begin("alice", d.path(), now), Err(MAX));
    }

    #[test]
    fn a_fault_is_not_a_guess() {
        let d = tempfile::tempdir().unwrap();
        let mut g = Guesses::default();
        let now = Instant::now();
        for _ in 0..20 {
            assert_eq!(g.begin("alice", d.path(), now), Ok(()));
            g.untried("alice", d.path());
        }
        assert!(!d.path().join(FILE).exists());
    }
}
