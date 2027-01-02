//! What a segment that came changes: RFC 9293 §3.10.7, and FreeBSD's
//! `tcp_do_segment` with its special cases.

use crate::connection::{Connection, Owes, Stands, Times, Why, HELD, SMALLEST, TIMES};
use crate::gaps::Piece;
use crate::numbers::Start;
use crate::segment::Segment;

/// RFC 7323, 5.5: a time older than this says nothing.
const OLD: u64 = 24 * 24 * 3600 * 1_000_000;

/// Bytes of a segment that belong into the ring.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Takes {
    /// From which byte to which, as the app counts them.
    pub bytes: Piece,
    /// So many bytes of the segment are before them.
    pub skip: u64,
}

impl Connection {
    /// This came, with so many bytes behind its head, and its sum and its
    /// ports were right.
    pub fn hears(&mut self, segment: &Segment, length: u64, now: u64) -> Option<Takes> {
        match self.stands {
            Stands::Begins => {
                self.hears_first(segment, now);
                None
            }
            Stands::Open => self.hears_more(segment, length, now),
            Stands::Over(_) => None,
        }
    }

    /// RFC 9293, 3.10.7.3. That both begin at the same time isn't known here.
    fn hears_first(&mut self, segment: &Segment, now: u64) {
        let ours = segment.wants.map(|wants| (wants, self.out.number(1)));
        let right = ours.is_some_and(|(wants, next)| wants == next) && self.next == 1;
        if segment.resets {
            if right {
                self.over(Why::Refused);
            }
            return;
        }
        if !right {
            // An older connection's: it is to know that it is none.
            if let Some((wants, _)) = ours.filter(|_| self.may_challenge(now)) {
                self.resets = Some((wants, None));
            }
            return;
        }
        if !segment.begins {
            return;
        }
        self.stands = Stands::Open;
        self.into = Start(segment.number);
        (self.came, self.said) = (1, 1);
        self.told = 1u64.saturating_add(u64::from(self.first_window()));
        let options = &segment.options;
        let theirs = options.longest.map_or(SMALLEST, u64::from);
        self.longest = self.longest.min(theirs.max(SMALLEST));
        self.knows_pieces = options.knows_pieces;
        if let Some(shift) = options.shift {
            self.shift_out = shift.min(14);
        } else {
            self.shift_in = 0;
        }
        if let Some((recent, _)) = options.times {
            self.times = Some(Times { recent, at: now });
            self.longest = self.longest.saturating_sub(TIMES);
        }
        self.pace = crate::pace::Pace::new(self.longest);
        // A window beside a beginning isn't shifted.
        self.widest = u64::from(segment.window);
        self.edge = 1u64.saturating_add(self.widest);
        self.edge_by = (0, 1);
        let news = self.sent.arrived(1, &[], (now, 0));
        if let Some(took) = news.took {
            self.trip.took(took);
        } else {
            // RFC 6298, 5.7: nothing is known, and it took long.
            self.pace.stops(false, 0);
        }
        (self.tries, self.long, self.again) = (0, None, None);
        self.last_heard = now;
        self.owes = Owes::Now;
    }

    /// It can't be. Whoever sent it is told how we stand, but not too often.
    fn challenges(&mut self, now: u64) {
        if self.may_challenge(now) {
            self.owes = Owes::Now;
        }
    }

    fn hears_more(&mut self, segment: &Segment, length: u64, now: u64) -> Option<Takes> {
        let from = self.into.count(segment.number, self.came);
        let end = from.map(|from| from.saturating_add(length));
        if segment.resets {
            // RFC 5961, 3.2.
            if from == Some(self.came) {
                // Once both have said that they end, it has no more to say.
                let all = self.ended && self.sent.upto() >= self.written;
                let done = all && self.is_all();
                self.over(if done { Why::Done } else { Why::Reset });
            } else if from.is_some_and(|from| from > self.came && from < self.told) {
                self.challenges(now);
            }
            return None;
        }
        if segment.begins {
            // RFC 5961, 4.2.
            self.challenges(now);
            return None;
        }
        let (Some(from), Some(end)) = (from, end) else {
            self.challenges(now);
            return None;
        };
        if !self.is_of_its_time(segment, now) {
            self.challenges(now);
            return None;
        }
        // Nothing behind what was allowed, but what asks at a shut window.
        if from > self.told {
            self.challenges(now);
            return None;
        }
        let wants = segment.wants?;
        let Some(wants) = self.out.count(wants, self.next) else {
            self.challenges(now);
            return None;
        };
        let oldest = self.sent.upto().saturating_sub(self.widest);
        if wants > self.next || wants < oldest {
            // RFC 5961, 5.2.
            self.challenges(now);
            return None;
        }
        self.last_heard = now;
        self.asked = 0;
        self.takes_time(segment, (from, end), now);
        self.is_answered(segment, (from, wants), now);
        if matches!(self.stands, Stands::Over(_)) {
            return None;
        }
        let takes = self.takes(segment, (from, end), now);
        self.may_be_done();
        takes
    }

    /// RFC 7323, 5.3: whether its time isn't before the last one's.
    fn is_of_its_time(&self, segment: &Segment, now: u64) -> bool {
        let Some(times) = &self.times else {
            return true;
        };
        let Some((time, _)) = segment.options.times else {
            return false;
        };
        let older = time.wrapping_sub(times.recent).cast_signed() < 0;
        !older || now.saturating_sub(times.at) > OLD
    }

    fn takes_time(&mut self, segment: &Segment, (from, end): Piece, now: u64) {
        if let (Some(times), Some((time, _))) = (&mut self.times, segment.options.times) {
            // Only what is at the place that we answered for last.
            if from <= self.said && end >= self.said {
                *times = Times {
                    recent: time,
                    at: now,
                };
            }
        }
    }

    fn is_answered(&mut self, segment: &Segment, (from, wants): (u64, u64), now: u64) {
        let window = u64::from(segment.window) << self.shift_out;
        let edge = wants.saturating_add(window);
        let (by, upto) = self.edge_by;
        let newer =
            by < from || (by == from && (upto < wants || (upto == wants && edge > self.edge)));
        if newer && wants >= self.sent.upto() {
            (self.edge, self.edge_by) = (edge, (from, wants));
            self.widest = self.widest.max(window);
        }
        if let Some((_, tries)) = &mut self.shut {
            // It lives.
            *tries = (*tries).min(6);
            if self.edge > self.next {
                self.shut = None;
            }
        }
        if wants < self.sent.upto() {
            return;
        }
        let mut pieces = [None; 4];
        if self.knows_pieces {
            for (to, piece) in pieces.iter_mut().zip(segment.options.pieces) {
                *to = piece.and_then(|(from, end)| {
                    let from = self.out.count(from, self.next)?;
                    let end = self.out.count(end, self.next)?;
                    (wants < from && from < end && end <= self.next).then_some((from, end))
                });
            }
        }
        let flight = self.next.saturating_sub(self.sent.upto());
        let before = self.sent.upto();
        let was_full = self.pace.is_full(self.sent.on_the_way(self.next));
        let news = self
            .sent
            .arrived(wants, &pieces, (now, self.trip.shortest()));
        if let Some(took) = news.took {
            self.trip.took(took);
        }
        if news.goes_on {
            self.goes_on(segment, now);
        }
        if news.arrived > 0 {
            self.probe = self.after(self.last_went.max(now), true);
        }
        self.looks(flight, now);
        self.pace.repaired(news.arrived);
        if news.goes_on && was_full && !self.pace.repairs() {
            let bytes = wants.saturating_sub(before);
            let took = (now, news.took, self.trip.mean());
            self.pace.grows(bytes, (wants, self.next), took);
        }
    }

    /// More is answered for than before.
    fn goes_on(&mut self, segment: &Segment, now: u64) {
        // Was the answer to what went first, before it went again? RFC 4015.
        let echo = segment.options.times.map(|(_, echo)| echo);
        let echo = echo.filter(|_| self.times.is_some());
        if let (Some(again), Some(echo)) = (self.again.take(), echo) {
            if echo.wrapping_sub(again).cast_signed() < 0 {
                self.pace.was_none();
                self.mends = None;
                self.sent.none_lost(self.next, now);
            } else if self.probed.is_some_and(|end| self.sent.upto() >= end) {
                // The probe mended what was lost, and it has to count: RFC
                // 8985, 7.4.
                self.pace.loses(self.pace.window());
                self.pace.is_repaired();
                self.pace.was_right();
            } else {
                self.pace.was_right();
            }
        }
        self.probed = None;
        self.tries = 0;
        self.long = self.after(now, false);
        if self.mends.is_some_and(|mends| self.sent.upto() >= mends) {
            self.mends = None;
            self.pace.is_repaired();
        }
    }

    /// When to do something if nothing is heard, counted from `from`.
    pub(crate) fn after(&self, from: u64, probe: bool) -> Option<u64> {
        if !self.under_way() {
            return None;
        }
        if !probe {
            return Some(from.saturating_add(self.trip.long(self.tries)));
        }
        if self.mends.is_some() || self.probed.is_some() || self.tries > 0 {
            return None;
        }
        let flight = self.next.saturating_sub(self.sent.upto());
        Some(from.saturating_add(self.trip.probe(flight <= self.longest)))
    }

    /// What is lost by now.
    pub(crate) fn looks(&mut self, flight: u64, now: u64) {
        let shortest = self.trip.shortest();
        self.lost_by = self.sent.looks((now, shortest), self.longest);
        if self.sent.first_lost().is_some() && self.mends.is_none() {
            self.pace.loses(flight);
            self.mends = Some(self.next);
            self.probe = None;
        }
    }

    /// Its bytes and its end.
    fn takes(&mut self, segment: &Segment, (from, end): Piece, now: u64) -> Option<Takes> {
        if from == end && !segment.ends {
            // RFC 9293: who asks with an old number is told how it stands.
            if from < self.came {
                self.owes = Owes::Now;
            }
            return None;
        }
        if self.left.is_some() && end > self.came {
            self.drops();
            return None;
        }
        // Where the other end said that it ends, that stays.
        let their_end = self.their_end.unwrap_or(u64::MAX);
        let most = self.told.min(their_end);
        let (first, last) = (from.max(self.came), end.min(most));
        if segment.ends && end <= self.told && self.their_end.is_none() {
            let beyond = self.gaps.all().last().is_some_and(|piece| piece.1 > end);
            if end >= self.came && !beyond {
                self.their_end = Some(end);
            }
        }
        let mut takes = None;
        // What is out of order, or there already, is answered at once.
        let mut at_once = first >= last || from > self.came || !self.gaps.all().is_empty();
        if first < last {
            let fits = if first == self.came {
                self.came = self.gaps.up_to(last).max(last);
                let came = self.came;
                self.gaps.drops(came);
                true
            } else {
                self.is_recent(first);
                self.gaps.put((first, last)).is_ok()
            };
            takes = fits.then_some(Takes {
                bytes: (first.saturating_sub(1), last.saturating_sub(1)),
                skip: first.saturating_sub(from),
            });
        }
        if self.their_end == Some(self.came) {
            // The end itself has a count too.
            self.came = self.came.saturating_add(1);
            self.told = self.told.max(self.came);
            at_once = true;
            let ours = self.written.saturating_add(1);
            self.keeps = self.ended && self.next >= ours;
        }
        self.owes = match self.owes {
            Owes::Nothing if !at_once => Owes::By(now.saturating_add(HELD)),
            // The second in a row, too.
            _ => Owes::Now,
        };
        takes
    }

    fn is_recent(&mut self, count: u64) {
        let same = |at: &u64| {
            self.gaps
                .with(*at)
                .is_some_and(|p| p.0 <= count && count <= p.1)
        };
        let n = self.recent.iter().position(same);
        let n = n.unwrap_or(3);
        if let Some(until) = self.recent.get_mut(..=n) {
            until.rotate_right(1);
        }
        if let Some(newest) = self.recent.first_mut() {
            *newest = count;
        }
    }

    /// Whether both ends are done.
    fn may_be_done(&mut self) {
        let ours = self.written.saturating_add(1);
        if self.ended && self.sent.upto() >= ours && self.is_all() {
            self.over(Why::Done);
        }
    }

    /// Somebody on the way said that nobody is there, with this number from
    /// what he had. Nobody can prove that, so it only counts while it begins,
    /// and only the second time.
    pub fn is_told_nobody(&mut self, number: u32) {
        if self.stands == Stands::Begins && number == self.out.number(0) {
            self.hints = self.hints.saturating_add(1);
            if self.hints >= 2 {
                self.over(Why::Nobody);
            }
        }
    }

    /// Somebody on the way said that what had this number was too long, and
    /// that so many bytes go behind a head of 20.
    pub fn is_told_too_long(&mut self, number: u32, longest: u64) {
        let count = self.out.count(number, self.next);
        let ours = count.is_some_and(|c| c >= self.sent.upto() && c < self.next);
        if !ours || self.stands != Stands::Open {
            return;
        }
        let times = if self.times.is_some() { TIMES } else { 0 };
        // 1280 is what every way has to take.
        let longest = longest.max(1240).saturating_sub(times);
        if longest < self.longest {
            self.longest = longest;
            self.pace.is_shorter(longest);
            self.sent.all_lost(self.next);
            // It isn't the way that is full.
            self.mends = Some(self.next);
        }
    }
}
