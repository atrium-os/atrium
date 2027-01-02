//! What is to be sent, and when: FreeBSD's `tcp_output` and its timers.

use crate::connection::{Connection, Goes, Owes, Stands, Why, BEGINS, TIMES, TRIES};
use crate::gaps::Piece;
use crate::segment::{Options, Segment, MOST_PIECES};

/// How often a sign of life is asked for before it is given up.
const ASKS: u32 = 8;
/// How often a shut window is asked: RFC 9293 wants the long timer's times.
const SHUT: (u64, u64) = (1_000_000, 60_000_000);
/// What goes behind a head once full packets seem to vanish.
const SAFE: u64 = 1220;

impl Connection {
    /// The next that is to be sent now, if anything is. To be asked until
    /// nothing is, and then again at [`Connection::when`].
    pub fn sends(&mut self, now: u64) -> Option<Goes> {
        if let Some((number, wants)) = self.resets.take() {
            let mut head = self.head((0, None), now);
            (head.number, head.wants, head.resets) = (number, wants, true);
            head.window = 0;
            return Some(Goes {
                segment: head,
                bytes: (0, 0),
            });
        }
        match self.stands {
            Stands::Begins => return self.begins(now),
            Stands::Over(_) if self.owes == Owes::Now => return Some(self.answers(now)),
            Stands::Over(_) => return None,
            Stands::Open => self.times_out(now),
        }
        let piece = (self.stands == Stands::Open).then(|| self.what_goes(now));
        if let Some(piece) = piece.flatten() {
            return Some(self.goes(piece, now));
        }
        if let Stands::Over(_) = self.stands {
            // Either of them may have ended it, and the other end is told.
            return self.resets.is_some().then(|| self.sends(now)).flatten();
        }
        let owed = match self.owes {
            Owes::Nothing => false,
            Owes::By(when) => when <= now,
            Owes::Now => true,
        };
        owed.then(|| self.answers(now))
    }

    fn begins(&mut self, now: u64) -> Option<Goes> {
        if self.long.is_none_or(|long| long > now) {
            return None;
        }
        if now.saturating_sub(self.began) >= BEGINS {
            self.over(Why::Silent);
            return None;
        }
        // Who never answers may choke on what he doesn't know.
        let plain = self.tries >= 3;
        let segment = Segment {
            from: self.opens.ports.0,
            to: self.opens.ports.1,
            number: self.out.number(0),
            begins: true,
            window: self.first_window(),
            options: Options {
                longest: Some(self.opens.longest),
                shift: (!plain).then_some(self.shift_in),
                knows_pieces: !plain,
                times: (!plain).then(|| (self.time(now), 0)),
                ..Options::default()
            },
            ..Segment::default()
        };
        self.sent.goes((0, 1), self.next > 0, (now, 0));
        (self.next, self.last_went) = (1, now);
        let long = now.saturating_add(self.trip.long(self.tries));
        self.long = Some(long.min(self.began.saturating_add(BEGINS)));
        self.tries = self.tries.saturating_add(1);
        Some(Goes {
            segment,
            bytes: (0, 0),
        })
    }

    pub(crate) fn first_window(&self) -> u16 {
        u16::try_from(self.opens.rings.1).unwrap_or(u16::MAX)
    }

    /// Whatever was to be done by now if nothing came.
    fn times_out(&mut self, now: u64) {
        let is = |when: Option<u64>| when.is_some_and(|when| when <= now);
        if is(self.left_at()) {
            self.drops();
            return;
        }
        if is(self.more) {
            self.more = None;
        }
        if is(self.lost_by) {
            let flight = self.next.saturating_sub(self.sent.upto());
            self.looks(flight, now);
        }
        if is(self.long) {
            self.was_long(now);
        }
        if is(self.asks_at()) {
            if self.asked >= ASKS {
                self.drops_as(Why::Silent);
                return;
            }
            self.asked = self.asked.saturating_add(1);
            self.owes = Owes::Now;
        }
    }

    fn drops_as(&mut self, why: Why) {
        self.drops();
        self.stands = Stands::Over(why);
    }

    /// The long timer: `tcp_timer_rexmt`.
    fn was_long(&mut self, now: u64) {
        if !self.under_way() {
            self.long = None;
            return;
        }
        if self.tries >= TRIES {
            self.drops_as(Why::Silent);
            return;
        }
        let flight = self.next.saturating_sub(self.sent.upto());
        let first = self.tries == 0;
        if first && self.again.is_none() {
            self.again = Some(self.time(now));
        }
        self.tries = self.tries.saturating_add(1);
        if self.tries == 2 && flight >= self.longest {
            // Perhaps somebody on the way swallows what is too long.
            let times = if self.times.is_some() { TIMES } else { 0 };
            self.longest = self.longest.min(SAFE.saturating_sub(times));
            self.pace.is_shorter(self.longest);
        }
        self.pace.stops(first, flight);
        self.sent.all_lost(self.next);
        self.mends = Some(self.next);
        (self.probe, self.probed, self.lost_by) = (None, None, None);
        self.long = Some(now.saturating_add(self.trip.long(self.tries)));
    }

    /// Our last count and one: behind the end, if that was said.
    fn all(&self) -> u64 {
        self.written.saturating_add(u64::from(self.ended))
    }

    /// The piece that goes now, whether it went before, and whether it is the
    /// probe.
    fn what_goes(&mut self, now: u64) -> Option<(Piece, (bool, bool))> {
        let on_the_way = self.sent.on_the_way(self.next);
        let room = self.pace.room(on_the_way);
        if let Some((from, end)) = self.sent.first_lost() {
            self.probe = None;
            let end = end.min(from.saturating_add(self.full()));
            let end = end.min(self.edge.max(from.saturating_add(1)));
            let fits = room >= end.saturating_sub(from) || on_the_way == 0;
            return fits.then_some(((from, end), (true, false)));
        }
        let asks = self.probe.is_some_and(|probe| probe <= now);
        let room = if on_the_way == 0 { u64::MAX } else { room };
        if let Some(piece) = self.what_is_new(room, asks, now) {
            return Some((piece, (false, asks)));
        }
        if !asks {
            return None;
        }
        self.probe = None;
        if !self.under_way() {
            return None;
        }
        let from = self.next.saturating_sub(self.full());
        Some(((from.max(self.sent.upto()), self.next), (true, true)))
    }

    fn what_is_new(&mut self, room: u64, asks: bool, now: u64) -> Option<Piece> {
        let all = self.all();
        if self.next >= all {
            self.shut = None;
            return None;
        }
        let owed = all.saturating_sub(self.next);
        let takes = self.edge.saturating_sub(self.next);
        let longest = self.full();
        let full = owed.min(longest);
        let many = full.min(takes);
        let some = many > 0 && many >= self.widest >> 1;
        if many < full && !some && !self.under_way() {
            return self.at_a_shut_window(many, now);
        }
        self.shut = None;
        let small = many < longest;
        if many == 0 || (many < full && !some) {
            return None;
        }
        if small && !self.ended {
            // Minshall's rule, and who says that more comes.
            let waits = self.small > self.sent.upto() || self.more.is_some();
            if waits && !asks {
                return None;
            }
        }
        // The probe may go beyond what the pace allows: RFC 8985, 7.3.
        (room >= many || asks).then(|| (self.next, self.next.saturating_add(many)))
    }

    /// Nothing is under way, and the window is too small: that is waited for,
    /// and then it is made do with what there is.
    fn at_a_shut_window(&mut self, many: u64, now: u64) -> Option<Piece> {
        let wait = |tries: u32| {
            let times = 1u64.checked_shl(tries).unwrap_or(u64::MAX);
            let wait = SHUT.0.saturating_mul(times).min(SHUT.1);
            now.saturating_add(wait)
        };
        if self.shut.is_none() {
            self.shut_at = now;
        }
        let (when, tries) = *self.shut.get_or_insert((wait(0), 0));
        if when > now {
            return None;
        }
        if tries >= TRIES {
            self.drops_as(Why::Silent);
            return None;
        }
        let more = tries.saturating_add(1);
        self.shut = Some((wait(more), more));
        if many > 0 {
            return Some((self.next, self.next.saturating_add(many)));
        }
        // An old number makes the other end say how it stands.
        self.asked = self.asked.max(1);
        self.owes = Owes::Now;
        None
    }

    fn goes(&mut self, (piece, (again, asks)): (Piece, (bool, bool)), now: u64) -> Goes {
        let (from, end) = piece;
        let long = self.trip.long(0);
        if !self.under_way() && now.saturating_sub(self.last_went) > long {
            self.pace.was_quiet();
        }
        let bytes = end.saturating_sub(from);
        self.sent.goes(piece, again, (now, self.trip.mean()));
        self.pace.went(bytes);
        if again {
            self.again = self.again.or(Some(self.time(now)));
        } else {
            if bytes < self.full() {
                self.small = end;
            }
            self.next = end;
        }
        self.last_went = now;
        if asks {
            self.probed = Some(self.next);
            self.long = None;
        }
        if self.long.is_none() {
            self.long = self.after(now, false);
        }
        self.probe = self.after(now, true);
        // The end has a count, and no byte.
        let last = end.min(self.written);
        let mut head = self.head((from, Some(())), now);
        head.ends = end > self.written;
        head.pushes = last == self.written && from < last;
        Goes {
            segment: head,
            bytes: (from.saturating_sub(1), last.saturating_sub(1)),
        }
    }

    /// One with nothing behind it.
    fn answers(&mut self, now: u64) -> Goes {
        // Who asks for a sign of life takes a number that is over.
        let asks = self.asked > 0 && !self.under_way();
        let from = if asks {
            self.last_went = now;
            self.next.saturating_sub(1)
        } else {
            self.next
        };
        Goes {
            segment: self.head((from, Some(())), now),
            bytes: (0, 0),
        }
    }

    /// A head with this count, and with all that is to be said of what came.
    fn head(&mut self, (count, answers): (u64, Option<()>), now: u64) -> Segment {
        let mut head = Segment {
            from: self.opens.ports.0,
            to: self.opens.ports.1,
            number: self.out.number(count),
            ..Segment::default()
        };
        head.options.times = self.times.map(|times| (self.time(now), times.recent));
        if answers.is_none() {
            return head;
        }
        head.wants = Some(self.into.number(self.came));
        head.window = self.window();
        if self.knows_pieces {
            head.options.pieces = self.pieces();
        }
        (self.owes, self.said) = (Owes::Nothing, self.came);
        head
    }

    /// How much may still come. It never takes back what it said, and doesn't
    /// speak of room that isn't worth a packet.
    fn window(&mut self) -> u16 {
        let may = self.may_come().max(self.told);
        let worth = u64::from(self.opens.rings.1 >> 2).min(self.longest);
        let more = may.saturating_sub(self.told);
        let edge = if more < worth { self.told } else { may };
        let window = edge.saturating_sub(self.came) >> self.shift_in;
        let window = u16::try_from(window).unwrap_or(u16::MAX);
        let said = u64::from(window) << self.shift_in;
        self.told = self.told.max(self.came.saturating_add(said));
        window
    }

    /// How many bytes go at once beside what is to be said of what came too
    /// early.
    fn full(&self) -> u64 {
        if !self.knows_pieces {
            return self.longest;
        }
        let count = self.pieces().iter().flatten().count();
        let takes = count.saturating_mul(8).saturating_add(4);
        let takes = if count == 0 { 0 } else { takes };
        let takes = u64::try_from(takes).unwrap_or(0);
        self.longest.saturating_sub(takes)
    }

    /// What came too early, the newest first.
    fn pieces(&self) -> [Option<(u32, u32)>; MOST_PIECES] {
        let mut pieces = [None; MOST_PIECES];
        // With times there is room for three.
        let most = if self.times.is_some() { 3 } else { 4 };
        let recent = self.recent.iter().filter_map(|at| self.gaps.with(*at));
        let mut count = 0usize;
        for (from, end) in recent.chain(self.gaps.all().iter().copied()) {
            let piece = Some((self.into.number(from), self.into.number(end)));
            if count < most && !pieces.contains(&piece) {
                if let Some(place) = pieces.get_mut(count) {
                    *place = piece;
                }
                count = count.saturating_add(1);
            }
        }
        pieces
    }
}
