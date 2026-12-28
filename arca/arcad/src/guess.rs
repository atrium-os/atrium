//! The limit on passcode guesses (arca.md §4.2): after [`FREE`] wrong ones in
//! a row, a user's store refuses every check for a lockout that doubles each
//! time, from [`FIRST`] up to [`MAX`]. A right one resets it.
//!
//! It counts per store and not per caller, here and not in Ostiarius, so that
//! whoever holds Vestibulum's or Ostiarius's uid is held to it too. The count is
//! on disk, and is raised before a guess is tried: neither a restart nor a kill
//! in the middle of a check gives a free one, a count that can't be saved allows
//! none, and one that ends in a fault stays counted. No wall clock is trusted. After a
//! restart the lockout that belongs to the count runs again in full.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use arca_store::Error;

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

/// Why a passcode may not be tried.
#[derive(Debug)]
pub enum Refused {
    /// Too many wrong ones: not for this long.
    Wait(Duration),
    /// The try could not be counted on disk.
    Unsaved(Error),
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
    /// why it must not be. `dir` is the store's directory.
    pub fn begin(&mut self, user: &str, dir: &Path, now: Instant) -> Result<(), Refused> {
        let s = *self.seen.entry(user.to_string()).or_insert_with(|| Seen { count: load(dir), last: now });
        let left = lockout(s.count).saturating_sub(now.saturating_duration_since(s.last));
        if !left.is_zero() {
            return Err(Refused::Wait(left));
        }
        self.set(user, dir, s.count.saturating_add(1), now).map_err(Refused::Unsaved)
    }

    /// The passcode was right, or a new one was set with the recovery key. A
    /// count that stays on disk only makes the store stricter after a restart.
    pub fn right(&mut self, user: &str, dir: &Path, now: Instant) {
        if let Err(e) = self.set(user, dir, 0, now) {
            eprintln!("arcad: the count of wrong passcodes for {user} is still on disk: {e:?}");
            self.seen.insert(user.to_string(), Seen { count: 0, last: now });
        }
    }

    fn set(&mut self, user: &str, dir: &Path, count: u32, last: Instant) -> Result<(), Error> {
        match count {
            0 => match std::fs::remove_file(dir.join(FILE)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(Error::Io(e)),
                _ => {}
            },
            n => crate::tpm::write_private_atomic(&dir.join(FILE), &n.to_le_bytes())?,
        }
        self.seen.insert(user.to_string(), Seen { count, last });
        Ok(())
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

    fn waits(r: Result<(), Refused>, how_long: Duration) -> bool {
        matches!(r, Err(Refused::Wait(d)) if d == how_long)
    }

    #[test]
    fn five_are_free_then_the_wait_doubles_to_an_hour() {
        let d = tempfile::tempdir().unwrap();
        let mut g = Guesses::default();
        let mut now = Instant::now();
        for _ in 0..FREE {
            assert!(g.begin("alice", d.path(), now).is_ok());
        }
        for secs in [60, 120, 240, 480, 960, 1920, 3600, 3600] {
            assert!(waits(g.begin("alice", d.path(), now), Duration::from_secs(secs)));
            now += Duration::from_secs(secs - 1);
            assert!(waits(g.begin("alice", d.path(), now), Duration::from_secs(1)));
            now += Duration::from_secs(1);
            assert!(g.begin("alice", d.path(), now).is_ok());
        }
        g.right("alice", d.path(), now);
        for _ in 0..FREE {
            assert!(g.begin("alice", d.path(), now).is_ok());
        }
        assert!(g.begin("alice", d.path(), now).is_err());
    }

    #[test]
    fn a_restart_gives_no_free_guess() {
        let d = tempfile::tempdir().unwrap();
        let now = Instant::now();
        // Killed in the middle of each check: only `begin` ran.
        for _ in 0..FREE {
            assert!(Guesses::default().begin("alice", d.path(), now).is_ok());
        }
        assert!(waits(Guesses::default().begin("alice", d.path(), now), FIRST));
        std::fs::write(d.path().join(FILE), b"torn").unwrap();
        assert!(Guesses::default().begin("alice", d.path(), now).is_err());
        std::fs::write(d.path().join(FILE), b"x").unwrap();
        assert!(waits(Guesses::default().begin("alice", d.path(), now), MAX));
    }

    #[test]
    fn a_count_that_cannot_be_saved_allows_no_guess() {
        let d = tempfile::tempdir().unwrap();
        let gone = d.path().join("gone");
        let mut g = Guesses::default();
        let now = Instant::now();
        assert!(matches!(g.begin("alice", &gone, now), Err(Refused::Unsaved(_))));
        // It was not tried, so it is not counted either.
        std::fs::create_dir(&gone).unwrap();
        for _ in 0..FREE {
            assert!(g.begin("alice", &gone, now).is_ok());
        }
        assert!(waits(g.begin("alice", &gone, now), FIRST));
    }
}
