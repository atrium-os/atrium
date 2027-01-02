//! Connections that are over and keep their port for a minute, in case the
//! other end didn't hear the last of it: `tcp_timewait.c`.

use crate::connection::{Connection, CHALLENGES, SECOND};
use crate::segment::Segment;

/// How long one is kept after the last that was heard of it.
pub const KEPT: u64 = 60 * SECOND;

/// What is left of one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Left {
    /// Our next number, and theirs.
    numbers: (u32, u32),
    /// The newest of their times, and what ours begin with.
    times: Option<(u32, u32)>,
    /// Until then, in milliseconds.
    until: u64,
    /// The answers in this second.
    answers: (u32, u32),
}

fn milliseconds(now: u64) -> u64 {
    now.checked_div(1000).unwrap_or(0)
}

fn low(of: u64) -> u32 {
    u32::try_from(of & 0xffff_ffff).unwrap_or(0)
}

impl Left {
    /// Of this one, which is over.
    #[must_use]
    pub fn of(connection: &Connection, now: u64) -> Left {
        let ours = connection.opens.times;
        Left {
            numbers: (
                connection.out.number(connection.next),
                connection.into.number(connection.came),
            ),
            times: connection.times.map(|times| (times.recent, ours)),
            until: milliseconds(now.saturating_add(KEPT)),
            answers: (0, 0),
        }
    }

    /// Whether its port is free again.
    #[must_use]
    pub fn is_over(&self, now: u64) -> bool {
        milliseconds(now) >= self.until
    }

    /// This came for it, with so many bytes: what is answered, if anything.
    pub fn hears(&mut self, segment: &Segment, length: u64, now: u64) -> Option<Segment> {
        let (next, wants) = self.numbers;
        // A reset changes nothing: RFC 1337.
        let nothing = length == 0
            && !segment.ends
            && !segment.begins
            && (segment.number, segment.wants) == (wants, Some(next));
        if segment.resets || nothing {
            return None;
        }
        let second = low(now.checked_div(SECOND).unwrap_or(0));
        let (since, count) = self.answers;
        let count = if since == second { count } else { 0 };
        self.answers = (second, count.saturating_add(1));
        if count >= CHALLENGES {
            return None;
        }
        if segment.ends {
            // It didn't hear of it: once more from the beginning.
            self.until = milliseconds(now.saturating_add(KEPT));
        }
        let mut answer = Segment {
            from: segment.to,
            to: segment.from,
            number: next,
            wants: Some(wants),
            ..Segment::default()
        };
        let time = low(milliseconds(now));
        answer.options.times = self
            .times
            .map(|(recent, ours)| (ours.wrapping_add(time), recent));
        Some(answer)
    }
}
