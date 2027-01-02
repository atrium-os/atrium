//! Lines for the log that are said again until they arrive: for a cell whose
//! lines are few, each of them said once.

use crate::calls::Severity;

/// What [`client::Says::say`](crate::client::Says::say) takes.
pub type Said = ((Severity, u64), &'static str);

/// Up to `N` lines that wait, the oldest first.
#[derive(Clone, Debug)]
pub struct Owes<const N: usize> {
    lines: [Option<Said>; N],
    next: u64,
}

impl<const N: usize> Owes<N> {
    /// None waits.
    #[must_use]
    pub const fn new() -> Owes<N> {
        Owes {
            lines: [None; N],
            next: 0,
        }
    }

    /// This is to be said. Of each text there is one, with the last number.
    /// If there is no room nobody hears of it, so `N` is how many texts the
    /// cell has.
    pub fn owes(&mut self, line: Said) {
        let (what, text) = line;
        let mut there = self.lines.iter_mut().flatten();
        if let Some(same) = there.find(|(_, is)| *is == text) {
            same.0 = what;
        } else if let Some(place) = self.lines.iter_mut().find(|place| place.is_none()) {
            *place = Some(line);
        }
    }

    /// Say by now what waits, one after the other. What doesn't arrive waits
    /// on, and all others with it, for so long.
    pub fn says(&mut self, now: u64, pause: u64, mut say: impl FnMut(&Said) -> bool) {
        if now < self.next {
            return;
        }
        for _ in 0..N {
            let Some(line) = self.lines.first().copied().flatten() else {
                return;
            };
            if !say(&line) {
                self.next = now.saturating_add(pause);
                return;
            }
            if let Some(first) = self.lines.first_mut() {
                *first = None;
            }
            self.lines.rotate_left(1);
        }
    }

    /// When there is something to say.
    #[must_use]
    pub fn next(&self) -> Option<u64> {
        self.lines.first().copied().flatten().map(|_| self.next)
    }
}

impl<const N: usize> Default for Owes<N> {
    fn default() -> Owes<N> {
        Owes::new()
    }
}
