//! Lines for the log that are said again until they arrive: for a cell whose
//! lines are few, each of them said once.

use crate::calls::Severity;

/// What [`client::Says::say`](crate::client::Says::say) takes.
pub type Said = ((Severity, u64), &'static str);

/// What is said, with how many there were, once other lines had no room.
pub const NO_ROOM: &str = "lines that had no room here";

/// Up to `N` lines that wait, the oldest first and none empty before one that
/// isn't.
#[derive(Clone, Debug)]
pub struct Owes<const N: usize> {
    lines: [Option<Said>; N],
    next: u64,
    /// How many had no room, and how many of them it was said of.
    lost: u64,
    told: u64,
}

impl<const N: usize> Owes<N> {
    /// None waits.
    #[must_use]
    pub const fn new() -> Owes<N> {
        Owes {
            lines: [None; N],
            next: 0,
            lost: 0,
            told: 0,
        }
    }

    /// This is to be said. Of each text there is one, with the last number.
    /// What has no room is counted ([`NO_ROOM`]); there is none of these if
    /// `N` is how many texts the cell has.
    pub fn owes(&mut self, line: Said) {
        let (what, text) = line;
        let mut there = self.lines.iter_mut().flatten();
        if let Some(same) = there.find(|(_, is)| *is == text) {
            same.0 = what;
        } else if let Some(place) = self.lines.iter_mut().find(|place| place.is_none()) {
            *place = Some(line);
        } else {
            self.lost = self.lost.saturating_add(1);
        }
        self.is_compact();
    }

    fn is_compact(&self) {
        let mut rest = self.lines.iter().skip_while(|line| line.is_some());
        debug_assert!(rest.all(Option::is_none), "a line behind an empty place");
    }

    /// The line that is next, if one waits.
    fn first(&self) -> Option<Said> {
        let lost = (self.lost != self.told).then_some(((Severity::Warning, self.lost), NO_ROOM));
        self.lines.first().copied().flatten().or(lost)
    }

    /// Say by now what waits, one after the other. What doesn't arrive waits
    /// on, and all others with it, for so long.
    pub fn says(&mut self, now: u64, pause: u64, mut say: impl FnMut(&Said) -> bool) {
        if now < self.next {
            return;
        }
        for _ in 0..=N {
            let Some(line) = self.first() else {
                return;
            };
            if !say(&line) {
                self.next = now.saturating_add(pause);
                return;
            }
            if line.1 == NO_ROOM {
                self.told = self.lost;
                continue;
            }
            if let Some(first) = self.lines.first_mut() {
                *first = None;
                self.lines.rotate_left(1);
            }
            self.is_compact();
        }
    }

    /// When there is something to say.
    #[must_use]
    pub fn next(&self) -> Option<u64> {
        self.first().map(|_| self.next)
    }
}

impl<const N: usize> Default for Owes<N> {
    fn default() -> Owes<N> {
        Owes::new()
    }
}
