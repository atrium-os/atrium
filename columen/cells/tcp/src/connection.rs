//! One connection that we begin, without its bytes: what is heard goes in
//! ([`Connection::hears`]), what is to be sent comes out
//! ([`Connection::sends`]), and the bytes themselves stay in the app's rings.
//!
//! All counts here begin with the beginning itself, which has nought; an app's
//! byte `n` has `n + 1`, and the end the one after the last byte. All times
//! are microseconds during which the machine was awake.

use crate::gaps::{Piece, Pieces};
use crate::numbers::Start;
use crate::pace::Pace;
use crate::segment::Segment;
use crate::sent::Sent;
use crate::trip::Trip;

/// How many gaps there may be in what comes.
pub const MOST_GAPS: usize = 32;
/// Whoever says less than this takes this: RFC 9293, 3.7.1.
pub(crate) const SMALLEST: u64 = 536;
/// The bytes that the times take in each head.
pub(crate) const TIMES: u64 = 12;
/// How long an answer may be held back.
pub(crate) const HELD: u64 = 40_000;
/// How long it is tried to begin.
pub(crate) const BEGINS: u64 = 120_000_000;
/// How often something is sent again before it is given up: FreeBSD's
/// `TCP_MAXRXTSHIFT`.
pub(crate) const TRIES: u32 = 12;
/// How long the other end may go on once nobody here reads any more.
pub(crate) const LEFT: u64 = 60_000_000;
/// How long after each other a sign of life is asked for.
const ASKS_EVERY: u64 = 10_000_000;
/// How long *more comes* holds a small piece back.
pub(crate) const MORE: u64 = 200_000;
/// At most so many answers a second to what can't be.
pub(crate) const CHALLENGES: u32 = 5;
pub(crate) const SECOND: u64 = 1_000_000;

/// What a connection is made from.
#[derive(Clone, Copy, Debug)]
pub struct Opens {
    /// Our port and theirs.
    pub ports: (u16, u16),
    /// Our first number: RFC 6528's.
    pub first: u32,
    /// What our times begin with, drawn.
    pub times: u32,
    /// How long the rings are for what goes, and for what comes.
    pub rings: (u32, u32),
    /// The most bytes behind a head of 20 that the way takes, for what goes
    /// and for what comes.
    pub longest: u16,
}

/// Why it is over.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Why {
    /// Both ends said that they are done.
    Done,
    /// Nobody is there.
    Nobody,
    /// It was refused.
    Refused,
    /// The other end says that there is no such connection.
    Reset,
    /// No answer for too long.
    Silent,
    /// We dropped it.
    Dropped,
}

/// How it stands.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stands {
    /// The other end hasn't answered yet.
    Begins,
    /// Both can write.
    Open,
    /// It is over.
    Over(Why),
}

/// The other end's times, and when the newest was taken.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Times {
    pub recent: u32,
    pub at: u64,
}

/// Whether an answer is owed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Owes {
    Nothing,
    /// By then.
    By(u64),
    Now,
}

/// The one connection.
#[derive(Clone, Debug)]
pub struct Connection {
    pub(crate) opens: Opens,
    pub(crate) stands: Stands,
    pub(crate) began: u64,

    // What goes.
    pub(crate) out: Start,
    /// Up to here the app wrote, and whether that was all.
    pub(crate) written: u64,
    pub(crate) ended: bool,
    /// More comes, until then.
    pub(crate) more: Option<u64>,
    /// Up to here it went, at least once.
    pub(crate) next: u64,
    pub(crate) sent: Sent,
    /// Up to here the other end takes it, and by which segment it said so.
    pub(crate) edge: u64,
    pub(crate) edge_by: (u64, u64),
    /// The largest window it ever had.
    pub(crate) widest: u64,
    pub(crate) shift_out: u8,
    /// The most bytes in one.
    pub(crate) longest: u64,
    pub(crate) pace: Pace,
    pub(crate) trip: Trip,
    /// Something was lost, and this is answered for when that is mended.
    pub(crate) mends: Option<u64>,
    /// The end of the last piece that went and was no full packet.
    pub(crate) small: u64,

    // When.
    pub(crate) tries: u32,
    pub(crate) long: Option<u64>,
    pub(crate) probe: Option<u64>,
    /// A probe went and nothing came since: the count that it went up to.
    pub(crate) probed: Option<u64>,
    pub(crate) lost_by: Option<u64>,
    /// The window is shut, and it is asked again then; so often it was.
    pub(crate) shut: Option<(u64, u32)>,
    /// Since when it is.
    pub(crate) shut_at: u64,
    pub(crate) last_went: u64,
    pub(crate) last_heard: u64,
    /// A sign of life is asked for after so long, and so many went unanswered.
    pub(crate) every: Option<u64>,
    pub(crate) asked: u32,
    /// Our time of the first that went again, in case it wasn't lost.
    pub(crate) again: Option<u32>,

    // What comes.
    pub(crate) into: Start,
    /// Up to here it came, and up to here the app read.
    pub(crate) came: u64,
    pub(crate) read: u64,
    /// Up to here the other end was told that it may send.
    pub(crate) told: u64,
    /// It was told that so much came.
    pub(crate) said: u64,
    pub(crate) shift_in: u8,
    pub(crate) gaps: Pieces<MOST_GAPS>,
    /// Where what came last is, the newest first.
    pub(crate) recent: [u64; 4],
    pub(crate) their_end: Option<u64>,
    pub(crate) knows_pieces: bool,
    pub(crate) times: Option<Times>,
    pub(crate) owes: Owes,
    /// Nobody reads any more, since then.
    pub(crate) left: Option<u64>,

    // Strangers.
    pub(crate) challenges: (u64, u32),
    pub(crate) hints: u32,
    /// A reset goes out with this number, and perhaps one that it answers.
    pub(crate) resets: Option<(u32, Option<u32>)>,
    /// It was us who ended first, so the port is kept for a while.
    pub(crate) keeps: bool,
}

/// What is to be sent: a head, and which of the app's bytes stand behind it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Goes {
    /// The head.
    pub segment: Segment,
    /// From which byte to which, as the app counts them.
    pub bytes: Piece,
}

/// By how much a window has to be shifted so that it can say so many bytes.
fn shift_for(ring: u32) -> u8 {
    let bits = 32u32.saturating_sub(ring.leading_zeros());
    u8::try_from(bits.saturating_sub(16)).unwrap_or(0).min(14)
}

impl Connection {
    /// A new one. [`Connection::sends`] has its first segment.
    #[must_use]
    pub fn new(opens: Opens, now: u64) -> Connection {
        let longest = u64::from(opens.longest).max(SMALLEST);
        Connection {
            opens,
            stands: Stands::Begins,
            began: now,
            out: Start(opens.first),
            written: 1,
            ended: false,
            more: None,
            next: 0,
            sent: Sent::new(),
            edge: 1,
            edge_by: (0, 0),
            widest: 0,
            shift_out: 0,
            longest,
            pace: Pace::new(longest),
            trip: Trip::default(),
            mends: None,
            small: 0,
            tries: 0,
            long: Some(now),
            probe: None,
            probed: None,
            lost_by: None,
            shut: None,
            shut_at: 0,
            last_went: now,
            last_heard: now,
            every: None,
            asked: 0,
            again: None,
            into: Start(0),
            came: 0,
            read: 1,
            told: 0,
            said: 0,
            shift_in: shift_for(opens.rings.1),
            gaps: Pieces::NONE,
            recent: [0; 4],
            their_end: None,
            knows_pieces: false,
            times: None,
            owes: Owes::Nothing,
            left: None,
            challenges: (now, 0),
            hints: 0,
            resets: None,
            keeps: false,
        }
    }

    /// How it stands.
    #[must_use]
    pub const fn stands(&self) -> Stands {
        self.stands
    }

    /// Whether the port has to stay with it for a minute, now that it is over.
    #[must_use]
    pub const fn keeps_its_port(&self) -> bool {
        self.keeps
    }

    /// How many bytes of what was written the other end has.
    #[must_use]
    pub fn has(&self) -> u64 {
        let upto = self.sent.upto().min(self.written);
        upto.saturating_sub(1)
    }

    /// How many bytes were written and have not arrived, as far as is known.
    #[must_use]
    pub fn waits(&self) -> u64 {
        let written = self.written.saturating_sub(1);
        written.saturating_sub(self.has())
    }

    /// How many bytes came.
    #[must_use]
    pub fn came(&self) -> u64 {
        let end = self.their_end.unwrap_or(u64::MAX);
        self.came.min(end).saturating_sub(1)
    }

    /// Whether the other end said that [`Connection::came`] was all.
    #[must_use]
    pub fn is_all(&self) -> bool {
        self.their_end.is_some_and(|end| self.came > end)
    }

    /// The app has written so many bytes since the beginning, and that was
    /// `all`, or `more` comes at once. Whether that can be: no more than the
    /// ring has room for.
    #[must_use]
    pub fn writes(&mut self, upto: u64, (all, more): (bool, bool), now: u64) -> bool {
        if !self.may_write(upto) {
            return false;
        }
        self.written = upto.saturating_add(1);
        self.ended |= all;
        self.more = (more && !self.ended).then_some(now.saturating_add(MORE));
        true
    }

    /// The app has read so many bytes since the beginning. Whether that can
    /// be: no more than came.
    #[must_use]
    pub fn reads(&mut self, upto: u64) -> bool {
        if !self.may_read(upto) {
            return false;
        }
        self.read = upto.saturating_add(1);
        // The other end is told once it is worth a packet.
        let worth = self.opens.rings.1 >> 1;
        let worth = u64::from(worth).min(self.longest.saturating_mul(2));
        let more = self.may_come().saturating_sub(self.told);
        if self.stands == Stands::Open && !self.is_all() && more >= worth {
            self.owes = Owes::Now;
        }
        true
    }

    /// Whether [`Connection::writes`] could have this count.
    #[must_use]
    pub fn may_write(&self, upto: u64) -> bool {
        let most = self.has().saturating_add(u64::from(self.opens.rings.0));
        let count = upto.saturating_add(1);
        count >= self.written && upto <= most && (!self.ended || count == self.written)
    }

    /// Whether [`Connection::reads`] could have this one.
    #[must_use]
    pub fn may_read(&self, upto: u64) -> bool {
        upto.saturating_add(1) >= self.read && upto <= self.came()
    }

    /// Up to where the ring has room, and a head can say so.
    pub(crate) fn may_come(&self) -> u64 {
        let most = u64::from(u16::MAX) << self.shift_in;
        let room = self.read.saturating_add(u64::from(self.opens.rings.1));
        room.min(self.came.saturating_add(most))
    }

    /// The app doesn't read any more, and has written all. What comes now is
    /// answered by a reset.
    pub fn leaves(&mut self, now: u64) {
        self.ended = true;
        self.more = None;
        self.left = self.left.or(Some(now));
        if self.stands == Stands::Begins {
            self.over(Why::Dropped);
        } else if self.came() > self.read.saturating_sub(1) {
            // RFC 2525, 2.17: it is to know that this was for nobody.
            self.drops();
        }
    }

    /// The connection is none any more, and the other end is told.
    pub fn drops(&mut self) {
        if self.stands == Stands::Open {
            let wants = self.into.number(self.came);
            self.resets = Some((self.out.number(self.next), Some(wants)));
        }
        self.over(Why::Dropped);
    }

    /// Ask for a sign of life after so much silence, or don't.
    pub const fn asks_every(&mut self, every: Option<u64>) {
        self.every = every;
        self.asked = 0;
    }

    pub(crate) const fn over(&mut self, why: Why) {
        if !matches!(self.stands, Stands::Over(_)) {
            self.stands = Stands::Over(why);
            (self.long, self.probe, self.lost_by) = (None, None, None);
            self.shut = None;
            if !matches!(why, Why::Done) {
                self.owes = Owes::Nothing;
            }
        }
    }

    /// Whether something went that isn't answered for.
    pub(crate) fn under_way(&self) -> bool {
        self.next > self.sent.upto()
    }

    /// Our time, for a head.
    pub(crate) fn time(&self, now: u64) -> u32 {
        let low = now.checked_div(1000).unwrap_or(0) & 0xffff_ffff;
        let low = u32::try_from(low).unwrap_or(0);
        self.opens.times.wrapping_add(low)
    }

    /// Whether something that can't be may be answered once more.
    pub(crate) const fn may_challenge(&mut self, now: u64) -> bool {
        let (since, count) = self.challenges;
        if now.saturating_sub(since) >= SECOND {
            self.challenges = (now, 1);
            return true;
        }
        self.challenges = (since, count.saturating_add(1));
        count < CHALLENGES
    }

    /// When [`Connection::sends`] is to be asked next, if nothing comes before.
    /// It is also to be asked after everything that was heard, and after all
    /// that the app said.
    #[must_use]
    pub fn when(&self) -> Option<u64> {
        if self.resets.is_some() || self.owes == Owes::Now {
            return Some(0);
        }
        if matches!(self.stands, Stands::Over(_)) {
            return None;
        }
        let owes = match self.owes {
            Owes::By(when) => Some(when),
            _ => None,
        };
        let all = [
            owes,
            self.asks_at(),
            self.left_at(),
            self.long,
            self.probe,
            self.lost_by,
            self.shut.map(|(when, _)| when),
            self.more,
        ];
        all.into_iter().flatten().min()
    }

    /// When it is over because nobody here reads any more, and the other end
    /// has all and doesn't end: `tcp_finwait2_timeout`.
    pub(crate) fn left_at(&self) -> Option<u64> {
        let since = self.left?;
        let since = if self.sent.upto() > self.written {
            since.max(self.last_heard)
        } else {
            // Whoever takes nothing doesn't keep this for ever either, as in
            // `tcp_timer_persist`.
            self.shut.map(|_| since.max(self.shut_at))?
        };
        Some(since.saturating_add(LEFT))
    }

    /// When a sign of life is asked for. Not while anything is under way: then
    /// the long timer finds out.
    pub(crate) fn asks_at(&self) -> Option<u64> {
        let every = self.every.filter(|_| !self.under_way())?;
        Some(if self.asked == 0 {
            self.last_heard.max(self.last_went).saturating_add(every)
        } else {
            self.last_went.saturating_add(ASKS_EVERY)
        })
    }
}
