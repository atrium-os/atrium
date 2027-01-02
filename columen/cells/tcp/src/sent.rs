//! When what was sent, and what of it is lost: RFC 8985 (RACK), by pieces that
//! went one after the other and not by single packets, so that the other end
//! can't choose how much there is to remember.

use crate::gaps::{Piece, Pieces};

/// How many such pieces are remembered.
pub const MOST_SENT: usize = 32;
/// What the other end has beyond what it has answered for: so many pieces.
pub const MOST_HAS: usize = 16;
/// Pieces that went within this part of a round trip are one.
const TOGETHER: u64 = 16;
/// How much later than another something may come, as a part of the shortest
/// round trip, before it was lost: RFC 8985, 6.2.
const LATER: u64 = 4;
/// So many later ones that arrived say at once that one is lost, as long as
/// nothing was seen to come in another order.
const LATER_ONES: u64 = 3;

/// A piece, from the first time that some of it went to the last.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Went {
    piece: Piece,
    first: u64,
    last: u64,
    /// It was sent before.
    again: bool,
}

impl Went {
    /// About when what is before `end` went.
    fn at(&self, end: u64) -> u64 {
        let all = u128::from(self.piece.1.saturating_sub(self.piece.0));
        let part = u128::from(end.saturating_sub(self.piece.0));
        let time = u128::from(self.last.saturating_sub(self.first));
        let time = time.saturating_mul(part).checked_div(all).unwrap_or(0);
        let time = u64::try_from(time).unwrap_or(u64::MAX);
        self.first.saturating_add(time).min(self.last)
    }
}

/// What is under way.
#[derive(Clone, Debug)]
pub struct Sent {
    /// By the time at which they went. A count that is in several went with the
    /// last of them.
    went: [Option<Went>; MOST_SENT],
    /// Answered for, or said to be there.
    upto: u64,
    has: Pieces<MOST_HAS>,
    /// What is lost, and did not go again yet.
    lost: Pieces<MOST_SENT>,
    /// The newest that arrived: when it went, to which count, and how long it
    /// took.
    newest: Option<(u64, u64, u64)>,
    /// Up to where anything has arrived.
    far: u64,
    /// Something arrived after what was sent later.
    other_order: bool,
}

/// What is new with an answer.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct News {
    /// How many bytes arrived by it that were not known to have.
    pub arrived: u64,
    /// It answers for more than any before.
    pub goes_on: bool,
    /// How long ago the last of it went, if it went only once.
    pub took: Option<u64>,
}

impl Sent {
    /// Nothing went yet.
    #[must_use]
    pub const fn new() -> Sent {
        Sent {
            went: [None; MOST_SENT],
            upto: 0,
            has: Pieces::NONE,
            lost: Pieces::NONE,
            newest: None,
            far: 0,
            other_order: false,
        }
    }

    /// Up to where the other end has all.
    #[must_use]
    pub const fn upto(&self) -> u64 {
        self.upto
    }

    /// How many bytes are on the way: of all up to `next` those that neither
    /// arrived nor are lost.
    #[must_use]
    pub fn on_the_way(&self, next: u64) -> u64 {
        let all = next.saturating_sub(self.upto);
        let not = self.has.sum().saturating_add(self.lost.sum());
        all.saturating_sub(not)
    }

    /// The first piece that is lost.
    #[must_use]
    pub fn first_lost(&self) -> Option<Piece> {
        self.lost.all().first().copied()
    }

    /// Whether the other end has said that something beyond a gap is there.
    #[must_use]
    pub fn has_gaps(&self) -> bool {
        !self.has.all().is_empty()
    }

    /// This piece goes now. `trip` is a round trip as it is known.
    pub fn goes(&mut self, piece: Piece, again: bool, (now, trip): (u64, u64)) {
        if again {
            self.found(piece);
        }
        let near = trip.checked_div(TOGETHER).unwrap_or(0);
        let count = self.went.iter().flatten().count();
        let last = count.checked_sub(1).and_then(|n| self.went.get_mut(n));
        if let Some(Some(last)) = last {
            let goes_on = last.piece.1 == piece.0 && last.again == again;
            if goes_on && now.saturating_sub(last.first) <= near {
                (last.piece.1, last.last) = (piece.1, now);
                return;
            }
        }
        let new = Went {
            piece,
            first: now,
            last: now,
            again,
        };
        if let Some(free) = self.went.iter_mut().find(|went| went.is_none()) {
            *free = Some(new);
            return;
        }
        // The two oldest become one. What is between them went later, and that
        // is what counts for it, or has arrived.
        if let [Some(old), Some(next), ..] = &mut self.went {
            *next = Went {
                piece: (old.piece.0.min(next.piece.0), old.piece.1.max(next.piece.1)),
                first: old.first,
                last: next.last,
                again: old.again || next.again,
            };
        }
        self.went.rotate_left(1);
        if let Some(last) = self.went.last_mut() {
            *last = Some(new);
        }
    }

    /// This is not lost any more.
    fn found(&mut self, (from, end): Piece) {
        let before = self.lost;
        self.lost = Pieces::NONE;
        for (a, b) in before.all() {
            // No more than one of them is cut in two, and another was cut off
            // the same.
            let _ = self.lost.put((*a, (*b).min(from)));
            let _ = self.lost.put(((*a).max(end), *b));
        }
    }

    /// The other end has all up to here, and these pieces beyond, which are
    /// within what was sent. `shortest` is the shortest round trip that there
    /// was.
    pub fn arrived(
        &mut self,
        upto: u64,
        pieces: &[Option<Piece>],
        (now, shortest): (u64, u64),
    ) -> News {
        let mut news = News::default();
        let cumulative = [Some((self.upto, upto))];
        for (from, end) in cumulative.iter().chain(pieces).flatten() {
            let mut at = (*from).max(self.upto);
            while let Some(new) = self.has.lacks((at, *end)) {
                let many = new.1.saturating_sub(new.0);
                if (*from, *end) != (self.upto, upto) && self.has.put(new).is_err() {
                    // It is said again with the next answer.
                    break;
                }
                news.arrived = news.arrived.saturating_add(many);
                let took = self.is_there(new, (now, shortest));
                news.took = took.or(news.took);
                at = new.1;
            }
        }
        if upto > self.upto {
            news.goes_on = true;
            // What it said that it has beyond isn't answered for by that.
            self.upto = upto;
            self.has.drops(upto);
            self.lost.drops(upto);
        }
        let (upto, has) = (self.upto, self.has);
        for place in &mut self.went {
            let gone = |went: &Went| has.lacks((went.piece.0.max(upto), went.piece.1)).is_none();
            if place.as_ref().is_some_and(gone) {
                *place = None;
            }
        }
        self.packs();
        news
    }

    /// No empty place before one that isn't.
    fn packs(&mut self) {
        let before = core::mem::replace(&mut self.went, [None; MOST_SENT]);
        for (to, from) in self.went.iter_mut().zip(before.into_iter().flatten()) {
            *to = Some(from);
        }
    }

    /// This piece has arrived. How long ago its last went, if only once.
    fn is_there(&mut self, piece: Piece, (now, shortest): (u64, u64)) -> Option<u64> {
        self.found(piece);
        let overlaps = |went: &Went| went.piece.0 < piece.1 && piece.0 < went.piece.1;
        let last = self.went.iter().flatten().rfind(|went| overlaps(went));
        let mut once = None;
        if let Some(went) = last.copied() {
            if piece.1 < self.far && !went.again {
                self.other_order = true;
            }
            let took = now.saturating_sub(went.first);
            if went.again && took < shortest {
                // That was the first one, which was late and not lost.
                self.other_order = true;
                self.far = self.far.max(piece.1);
                return None;
            }
            let end = went.piece.1.min(piece.1);
            if !went.again {
                once = Some(now.saturating_sub(went.at(end)));
            }
            let newer = |(last, far, _): (u64, u64, u64)| (went.last, end) > (last, far);
            if self.newest.is_none_or(newer) {
                self.newest = Some((went.last, end, took));
            }
        }
        self.far = self.far.max(piece.1);
        once
    }

    /// Look for what is lost by now, with the shortest round trip that there
    /// was, and the longest packet. When to look again, if something may be.
    pub fn looks(&mut self, (now, shortest): (u64, u64), longest: u64) -> Option<u64> {
        let (last, far, took) = self.newest?;
        let early = self.has.sum() >= longest.saturating_mul(LATER_ONES);
        let wait = if early && !self.other_order {
            0
        } else {
            shortest.checked_div(LATER).unwrap_or(0)
        };
        let mut next: Option<u64> = None;
        for n in 0..MOST_SENT {
            let Some(Some(went)) = self.went.get(n).copied() else {
                break;
            };
            // Of the same piece only what is before the newest.
            let end = match went.last.cmp(&last) {
                core::cmp::Ordering::Less => went.piece.1,
                core::cmp::Ordering::Equal => went.piece.1.min(far),
                core::cmp::Ordering::Greater => break,
            };
            let when = went.last.saturating_add(took).saturating_add(wait);
            let mut at = went.piece.0.max(self.upto);
            while let Some((from, end)) = self.still((at, end), n) {
                at = end;
                if now >= when {
                    // It has as many places as there are pieces under way, and
                    // what has none is found the next time.
                    let _ = self.lost.put((from, end));
                } else {
                    next = Some(next.map_or(when, |next| next.min(when)));
                }
            }
        }
        next
    }

    /// The first part of this piece that is under way since the `n`th went.
    fn still(&self, (mut at, end): Piece, n: usize) -> Option<Piece> {
        while at < end {
            let (from, mut end) = self.has.lacks((at, end))?;
            let (from, e) = self.lost.lacks((from, end))?;
            end = end.min(e);
            // Not what went again later.
            let later = || self.went.iter().skip(n.saturating_add(1)).flatten();
            let over = later().find(|w| w.piece.0 <= from && from < w.piece.1);
            if let Some(over) = over {
                at = over.piece.1;
                continue;
            }
            let next = later().map(|w| w.piece.0).filter(|next| *next > from);
            let end = next.min().map_or(end, |next| next.min(end));
            return Some((from, end));
        }
        None
    }

    /// Nothing was heard for too long: all up to `next` is lost, also what the
    /// other end said that it has, which it may have thrown away (RFC 2018, 8).
    pub fn all_lost(&mut self, next: u64) {
        (self.lost, self.has) = (Pieces::NONE, Pieces::NONE);
        let _ = self.lost.put((self.upto, next));
        self.went = [None; MOST_SENT];
    }

    /// Nothing was lost after all: it is under way, as if it went now.
    pub fn none_lost(&mut self, next: u64, now: u64) {
        self.lost = Pieces::NONE;
        self.went = [None; MOST_SENT];
        if self.upto < next {
            self.goes((self.upto, next), true, (now, 0));
        }
    }

    /// When the last of them went.
    #[must_use]
    pub fn last(&self) -> Option<u64> {
        let last = self.went.iter().flatten().next_back();
        last.map(|went| went.last)
    }
}

impl Default for Sent {
    fn default() -> Sent {
        Sent::new()
    }
}
