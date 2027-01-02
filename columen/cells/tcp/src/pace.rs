//! How much may be on the way: CUBIC (RFC 9438), its beginning with HyStart++
//! (RFC 9406), and how it goes on while something is sent again (PRR, RFC
//! 6937). In bytes and microseconds, and whole numbers.

/// So many packets at first: RFC 6928.
const FIRST: u64 = 10;
/// At least so many, whatever was lost.
const LEAST: u64 = 2;
/// What is left of the window after a loss, in tenths.
const LEFT: u64 = 7;
/// By how much of a packet the window grows in a round trip where CUBIC would
/// be slower than Reno: 3 (1 - 0.7) / (1 + 0.7), in thousandths.
const RENO: u64 = 529;
/// HyStart++: the samples in a round before it is judged, and how much longer
/// a round trip has to be than the last round's: an eighth, within these.
const SAMPLES: u32 = 8;
/// See [`SAMPLES`].
const LONGER: (u64, u64) = (4_000, 16_000);
/// How much slower it grows once that is so, and for how many rounds.
const SLOWER: u64 = 4;
/// See [`SLOWER`].
const ROUNDS: u32 = 5;
/// At most so many packets count of one answer in the beginning.
const AT_ONCE: u64 = 8;
/// A window of more is never wanted.
const MOST: u64 = 1 << 30;

/// The beginning's rounds.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
struct Round {
    /// It is over when this count is answered for.
    ends: u64,
    samples: u32,
    /// The shortest round trip in it, and in the one before.
    shortest: u64,
    before: u64,
    /// The round trips became longer: with this one, and for so many rounds.
    slow: Option<(u64, u32)>,
}

/// Since the last loss.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Curve {
    began: u64,
    /// After this many microseconds it is where it was before.
    k: u64,
    /// Where it was.
    top: u64,
    /// What Reno would have by now, and the rest of its last packet.
    reno: u64,
    rest: u64,
}

/// Something is sent again.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Repairs {
    /// How much was on the way when it began.
    from: u64,
    arrived: u64,
    sent: u64,
    /// What may go once the window isn't too full any more: what arrived with
    /// the last answer, and one packet.
    may: u64,
}

/// The window.
#[derive(Clone, Debug)]
pub struct Pace {
    /// The longest packet.
    longest: u64,
    window: u64,
    /// Below it the window doubles with each round trip.
    bend: u64,
    round: Round,
    curve: Option<Curve>,
    /// The window of the last loss, as CUBIC has it.
    top: u64,
    repairs: Option<Repairs>,
    /// The window and the bend before the last loss, in case it was none.
    before: Option<(u64, u64, u64)>,
}

/// The third root, rounded down.
fn third_root(of: u64) -> u64 {
    let (mut low, mut high) = (0u64, 1u64 << 22);
    // The answer is below 2^21.4, and each turn halves where it can be.
    for _ in 0..23 {
        let middle = low.midpoint(high);
        let cube = u128::from(middle).pow(3);
        if cube <= u128::from(of) {
            low = middle;
        } else {
            high = middle;
        }
    }
    low
}

fn part(of: u64, by: u64, among: u64) -> u64 {
    let all = u128::from(of).saturating_mul(u128::from(by));
    let all = all.checked_div(u128::from(among)).unwrap_or(0);
    u64::try_from(all).unwrap_or(u64::MAX)
}

impl Pace {
    /// At the beginning, with packets of at most so many bytes.
    #[must_use]
    pub fn new(longest: u64) -> Pace {
        let longest = longest.max(1);
        Pace {
            longest,
            window: longest.saturating_mul(FIRST),
            bend: MOST,
            round: Round::default(),
            curve: None,
            top: 0,
            repairs: None,
            before: None,
        }
    }

    /// The window.
    #[must_use]
    pub const fn window(&self) -> u64 {
        self.window
    }

    /// Whether something is sent again, and the window belongs to that.
    #[must_use]
    pub const fn repairs(&self) -> bool {
        self.repairs.is_some()
    }

    /// How much may go now, if so much is on the way. While something is sent
    /// again, [`Pace::repaired`] comes first with each answer.
    #[must_use]
    pub fn room(&self, on_the_way: u64) -> u64 {
        let Some(repairs) = &self.repairs else {
            return self.window.saturating_sub(on_the_way);
        };
        if on_the_way > self.bend {
            // As slowly as what arrives makes room, but the first at once.
            let all = part(repairs.arrived, self.bend, repairs.from.max(1));
            let may = all.saturating_sub(repairs.sent);
            if repairs.sent == 0 {
                may.max(self.longest)
            } else {
                may
            }
        } else {
            repairs.may.min(self.bend.saturating_sub(on_the_way))
        }
    }

    /// Whether so much on the way is what the window allows, about: only then
    /// has it been tried whether more would go.
    #[must_use]
    pub const fn is_full(&self, on_the_way: u64) -> bool {
        if self.window < self.bend {
            on_the_way.saturating_mul(2) >= self.window
        } else {
            on_the_way.saturating_add(self.longest.saturating_mul(4)) >= self.window
        }
    }

    /// So many bytes went.
    pub fn went(&mut self, bytes: u64) {
        if let Some(repairs) = &mut self.repairs {
            repairs.sent = repairs.sent.saturating_add(bytes);
            repairs.may = repairs.may.saturating_sub(bytes);
        }
    }

    /// So many arrived while something is sent again.
    pub fn repaired(&mut self, arrived: u64) {
        if let Some(repairs) = &mut self.repairs {
            repairs.arrived = repairs.arrived.saturating_add(arrived);
            let kept = repairs.arrived.saturating_sub(repairs.sent);
            repairs.may = kept.max(arrived).saturating_add(self.longest);
        }
    }

    /// Something was lost, with so much on the way. The window is smaller from
    /// here on.
    pub fn loses(&mut self, on_the_way: u64) {
        self.before = Some((self.window, self.bend, self.top));
        self.falls(self.window);
        self.repairs = Some(Repairs {
            from: on_the_way,
            arrived: 0,
            sent: 0,
            may: self.longest,
        });
    }

    fn falls(&mut self, from: u64) {
        // If it was lower than the last time others want room: give some.
        self.top = if from < self.top {
            part(from, 10 + LEFT, 20)
        } else {
            from
        };
        let least = self.longest.saturating_mul(LEAST);
        self.bend = part(from, LEFT, 10).max(least);
        self.curve = None;
    }

    /// What was lost has arrived, or the long timer takes over.
    pub fn is_repaired(&mut self) {
        if self.repairs.take().is_some() {
            self.window = self.bend;
        }
    }

    /// Nothing was heard for too long. It begins anew with one packet, up to
    /// where the window falls to. Only the first time in a row counts.
    pub fn stops(&mut self, first: bool, on_the_way: u64) {
        if first {
            if self.repairs.is_none() {
                self.before = Some((self.window, self.bend, self.top));
            }
            self.falls(on_the_way.max(self.longest));
        }
        self.repairs = None;
        self.window = self.longest;
        self.round = Round::default();
    }

    /// Nothing had been lost: all is as before.
    pub fn was_none(&mut self) {
        if let Some((window, bend, top)) = self.before.take() {
            self.repairs = None;
            (self.window, self.bend, self.top) = (self.window.max(window), bend, top);
            self.curve = None;
        }
    }

    /// Packets are shorter from here on.
    pub fn is_shorter(&mut self, longest: u64) {
        self.longest = self.longest.min(longest.max(1));
    }

    /// Something had been lost: what was before is over.
    pub const fn was_right(&mut self) {
        self.before = None;
    }

    /// It was quiet for longer than an answer may take: what the window says is
    /// old. RFC 9293 has it begin anew with what one may at first.
    pub fn was_quiet(&mut self) {
        let first = self.longest.saturating_mul(FIRST);
        if self.repairs.is_none() && self.window > first {
            self.bend = self.bend.max(part(self.window, 3, 4));
            self.window = first;
            self.curve = None;
            self.round = Round::default();
        }
    }

    /// So many bytes were answered for, and the window was full. `upto` is
    /// what is answered for, `next` what goes next, `trip` how long that round
    /// trip took, if it was measured, and the mean.
    pub fn grows(
        &mut self,
        bytes: u64,
        (upto, next): (u64, u64),
        (now, took, mean): (u64, Option<u64>, u64),
    ) {
        if self.repairs.is_some() {
            return;
        }
        if self.window < self.bend {
            self.begins(bytes, (upto, next), took);
        } else {
            self.curves(bytes, now, mean);
        }
        self.window = self.window.min(MOST);
    }

    fn begins(&mut self, bytes: u64, (upto, next): (u64, u64), took: Option<u64>) {
        let most = self.longest.saturating_mul(AT_ONCE);
        let more = bytes.min(most);
        let round = &mut self.round;
        if let Some(took) = took {
            round.samples = round.samples.saturating_add(1);
            if round.shortest == 0 || took < round.shortest {
                round.shortest = took;
            }
        }
        let enough = round.samples >= SAMPLES && round.before != 0;
        let (more, mut over) = match round.slow {
            None => {
                let least = (round.before >> 3).clamp(LONGER.0, LONGER.1);
                if enough && round.shortest >= round.before.saturating_add(least) {
                    round.slow = Some((round.shortest, 0));
                }
                (more, false)
            }
            Some((longer, _)) => {
                if enough && round.shortest < longer {
                    // It was noise.
                    round.slow = None;
                }
                (more.checked_div(SLOWER).unwrap_or(0), false)
            }
        };
        if upto >= round.ends {
            if let Some((_, rounds)) = &mut round.slow {
                *rounds = rounds.saturating_add(1);
                over = *rounds >= ROUNDS;
            }
            *round = Round {
                ends: next,
                samples: 0,
                shortest: 0,
                before: if round.shortest == 0 {
                    round.before
                } else {
                    round.shortest
                },
                slow: round.slow,
            };
        }
        self.window = self.window.saturating_add(more);
        if over {
            self.bend = self.window;
        }
    }

    fn curves(&mut self, bytes: u64, now: u64, mean: u64) {
        let (longest, window) = (self.longest, self.window);
        let top = self.top;
        let curve = self.curve.get_or_insert_with(|| {
            // How many packets it is below where it was, over C = 0.4, in
            // seconds to the third power; here in microseconds.
            let below = top.saturating_sub(window);
            let cube = part(below, 2_500_000_000, longest);
            // In milliseconds, as their third power fits.
            let k = third_root(cube).saturating_mul(1000);
            Curve {
                began: now,
                k,
                top: top.max(window),
                reno: window,
                rest: 0,
            }
        });
        // Where CUBIC is a round trip from now.
        let at = now.saturating_sub(curve.began).saturating_add(mean);
        let (off, above) = (at.abs_diff(curve.k), at >= curve.k);
        let off = u128::from(off.checked_div(1000).unwrap_or(0).min(1 << 22));
        // 0.4 packets a second to the third power, from milliseconds.
        let cube = off.saturating_pow(3).saturating_mul(u128::from(longest));
        let cube = cube.checked_div(2_500_000_000).unwrap_or(0);
        let cube = u64::try_from(cube).unwrap_or(MOST);
        let cubic = if above {
            curve.top.saturating_add(cube)
        } else {
            curve.top.saturating_sub(cube)
        };
        let cubic = cubic.clamp(window, window.saturating_add(window >> 1));
        // What Reno would have: a part of a packet for each window.
        let by = if curve.reno < top { RENO } else { 1000 };
        let all = part(bytes, longest.saturating_mul(by), 1000).saturating_add(curve.rest);
        let more = all.checked_div(window.max(1)).unwrap_or(0);
        curve.rest = all.saturating_sub(more.saturating_mul(window));
        curve.reno = curve.reno.saturating_add(more);
        let grown = part(cubic.saturating_sub(window), bytes, window);
        self.window = window.saturating_add(grown).max(curve.reno);
    }
}
