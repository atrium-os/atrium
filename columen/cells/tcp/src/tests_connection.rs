//! Two ends against each other, over a way that loses, delays, doubles and
//! mixes up; with a clock that is turned by hand.

#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::cast_possible_truncation
)]

extern crate std;

use crate::connection::{Connection, Goes, Opens, Owes, Stands, Times, Why, HELD, SMALLEST, TIMES};
use crate::minute::{Left, KEPT};
use crate::numbers::Start;
use crate::pace::Pace;
use crate::segment::{Options, Segment, MOST};
use crate::tests_parts::Chance;
use std::collections::BTreeMap;
use std::vec;
use std::vec::Vec;

/// How many ways are gone in one test.
const TIMES_ALL: u64 = 1500;
const MS: u64 = 1000;
const SECOND: u64 = 1000 * MS;
/// A head without options.
const TCP: usize = 20;

/// What the way does, in 1000.
#[derive(Clone, Copy, Debug, Default)]
struct Way {
    loses: u64,
    doubles: u64,
    late: u64,
    /// One way, and how much more if it is late, in microseconds.
    takes: u64,
    more: u64,
    /// From when to when nothing gets through.
    cut: (u64, u64),
}

fn byte(who: usize, n: u64) -> u8 {
    (n.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 56) as u8 ^ (who as u8)
}

struct End {
    c: Connection,
    rings: (Vec<u8>, Vec<u8>),
    all: u64,
    wrote: u64,
    read: u64,
    went: u64,
    went_bytes: u64,
}

impl End {
    fn new(c: Connection, all: u64) -> End {
        let (out, into) = c.opens.rings;
        End {
            c,
            rings: (vec![0; out as usize], vec![0; into as usize]),
            all,
            wrote: 0,
            read: 0,
            went: 0,
            went_bytes: 0,
        }
    }

    /// The app does some of its work.
    fn app(&mut self, who: usize, chance: &mut Chance, now: u64) {
        let ring = self.rings.0.len() as u64;
        let room = (self.c.has() + ring - self.wrote).min(self.all - self.wrote);
        let bits = chance.below(23);
        let many = room.min(chance.below(1 << bits));
        for n in self.wrote..self.wrote + many {
            self.rings.0[(n % ring) as usize] = byte(who, n);
        }
        self.wrote += many;
        let more = chance.below(20) == 0;
        assert!(self
            .c
            .writes(self.wrote, (self.wrote == self.all, more), now));
        let came = self.c.came();
        let many = (came - self.read).min(chance.below(1 << bits));
        let ring = self.rings.1.len() as u64;
        for n in self.read..self.read + many {
            assert_eq!(self.rings.1[(n % ring) as usize], byte(1 - who, n), "{n}");
        }
        self.read += many;
        assert!(self.c.reads(self.read));
    }

    /// What goes, as it is on the way.
    fn packet(&mut self, goes: &Goes) -> Vec<u8> {
        let mut head = [0; MOST];
        let long = goes.segment.write(&mut head).unwrap();
        let mut packet = head[..long].to_vec();
        let ring = self.rings.0.len() as u64;
        assert!(goes.bytes.1 <= self.wrote, "{goes:?}");
        for n in goes.bytes.0..goes.bytes.1 {
            packet.push(self.rings.0[(n % ring) as usize]);
        }
        let most = TCP + usize::from(self.c.opens.longest).max(SMALLEST as usize);
        assert!(packet.len() <= most, "{goes:?}");
        self.went += 1;
        self.went_bytes += goes.bytes.1 - goes.bytes.0;
        packet
    }

    fn hears(&mut self, packet: &[u8], now: u64) {
        let (segment, begin) = Segment::read(packet).unwrap();
        let bytes = &packet[begin..];
        if let Stands::Over(why) = self.c.stands() {
            // The table of ports that are kept answers in its place.
            let at = (segment.number, segment.wants);
            let (number, wants) = (
                self.c.out.number(self.c.next),
                self.c.into.number(self.c.came),
            );
            let nothing = bytes.is_empty() && !segment.ends && at == (wants, Some(number));
            if why == Why::Done && self.c.keeps && !segment.resets && !nothing {
                self.c.owes = Owes::Now;
            }
            return;
        }
        let Some(takes) = self.c.hears(&segment, bytes.len() as u64, now) else {
            return;
        };
        let ring = self.rings.1.len() as u64;
        assert!(takes.bytes.1 <= self.read + ring, "beyond the ring");
        assert!(takes.bytes.0 >= self.read, "what was read already");
        for (n, place) in (takes.bytes.0..takes.bytes.1).zip(takes.skip..) {
            self.rings.1[(n % ring) as usize] = bytes[place as usize];
        }
    }
}

/// The end that answers a beginning, and its answer.
fn answers_to(opens: Opens, first: &Segment, now: u64) -> (Connection, Segment) {
    let mut c = Connection::new(opens, now);
    c.stands = Stands::Open;
    c.into = Start(first.number);
    (c.came, c.said) = (1, 1);
    let window = c.first_window();
    c.told = 1 + u64::from(window);
    let theirs = first.options.longest.map_or(SMALLEST, u64::from);
    c.longest = c.longest.min(theirs.max(SMALLEST));
    c.knows_pieces = first.options.knows_pieces;
    let shift = first.options.shift.map(|_| c.shift_in);
    if let Some(shift) = first.options.shift {
        c.shift_out = shift;
    } else {
        c.shift_in = 0;
    }
    if let Some((recent, _)) = first.options.times {
        c.times = Some(Times { recent, at: now });
        c.longest -= TIMES;
    }
    c.pace = Pace::new(c.longest);
    c.widest = u64::from(first.window);
    c.edge = 1 + c.widest;
    c.sent.goes((0, 1), false, (now, 0));
    c.next = 1;
    c.long = None;
    let segment = Segment {
        from: opens.ports.0,
        to: opens.ports.1,
        number: c.out.number(0),
        wants: Some(c.into.number(1)),
        begins: true,
        window,
        options: Options {
            longest: Some(opens.longest),
            shift,
            knows_pieces: c.knows_pieces,
            times: c.times.map(|times| (c.time(now), times.recent)),
            ..Options::default()
        },
        ..Segment::default()
    };
    (c, segment)
}

fn opens(chance: &mut Chance, ports: (u16, u16), rings: (u32, u32), longest: u16) -> Opens {
    Opens {
        ports,
        first: chance.next() as u32,
        times: chance.next() as u32,
        rings,
        longest,
    }
}

#[derive(Debug, Default)]
struct Result {
    time: u64,
    went: [u64; 2],
    bytes: [u64; 2],
}

/// Everything that both write arrives at the other, and both come to an end.
fn talk(
    chance: &mut Chance,
    way: &Way,
    opens: (Opens, Opens),
    all: (u64, u64),
    app_every: u64,
) -> Result {
    let mut now = 1000 * SECOND;
    let limit = now + 1200 * SECOND;
    let start = now;
    let mut wire: BTreeMap<(u64, u64), (usize, Vec<u8>)> = BTreeMap::new();
    let mut count = 0u64;
    let mut ends: [Option<End>; 2] = [Some(End::new(Connection::new(opens.0, now), all.0)), None];
    let mut begun = None;
    let mut next_app = now;
    while now < limit {
        for who in 0..2 {
            let other = ends[1 - who].as_ref();
            let other_told = other.map(|end| end.c.told.max(1 + u64::from(end.c.first_window())));
            let Some(end) = &mut ends[who] else {
                continue;
            };
            let mut packets = Vec::new();
            for n in 0.. {
                assert!(n < 20_000, "no end of packets: {:?}", end.c);
                // Who answers a beginning waits for the answer to that.
                let waits = who == 1 && end.c.sent.upto() == 0;
                let Some(goes) = (!waits).then(|| end.c.sends(now)).flatten() else {
                    break;
                };
                if let Some(told) = other_told.filter(|_| goes.bytes.1 > 0) {
                    assert!(goes.bytes.1 < told, "{goes:?} beyond {told}");
                }
                assert!(goes.bytes.1 - goes.bytes.0 <= u64::from(end.c.opens.longest));
                packets.push(end.packet(&goes));
            }
            if who == 1 {
                if let Some(answer) = begun.take() {
                    let mut head = [0; MOST];
                    let segment: Segment = answer;
                    let long = segment.write(&mut head).unwrap();
                    packets.push(head[..long].to_vec());
                }
            }
            for packet in packets {
                let times = 1 + u64::from(chance.below(1000) < way.doubles);
                for _ in 0..times {
                    let cut = (way.cut.0..way.cut.1).contains(&(now - start));
                    if cut || chance.below(1000) < way.loses {
                        continue;
                    }
                    let late = chance.below(1000) < way.late;
                    let more = if late { chance.below(way.more) } else { 0 };
                    count += 1;
                    wire.insert((now + way.takes + more, count), (1 - who, packet.clone()));
                }
            }
        }
        let whole =
            |end: &End, other: u64| end.c.stands() == Stands::Over(Why::Done) && end.read == other;
        if let Some(a) = &ends[0] {
            let bad = way.loses >= 200 || way.cut.1 > 0;
            if bad && a.c.stands() == Stands::Over(Why::Silent) && a.c.came == 0 {
                // All seven beginnings were lost.
                return Result::default();
            }
        }
        if let [Some(a), Some(b)] = &ends {
            if whole(a, all.1) && whole(b, all.0) {
                assert!(a.c.keeps_its_port() || b.c.keeps_its_port());
                return Result {
                    time: now - start,
                    went: [a.went, b.went],
                    bytes: [a.went_bytes, b.went_bytes],
                };
            }
            for end in [a, b] {
                let fine = matches!(
                    end.c.stands(),
                    Stands::Begins | Stands::Open | Stands::Over(Why::Done)
                );
                assert!(fine, "{:?}", end.c);
            }
        }
        let first = wire.first_key_value().map(|((when, _), _)| *when);
        let heard = |end: &&End| end.c.came == 0 || end.c.sent.upto() > 0;
        let whens = ends.iter().flatten().filter(heard);
        let whens = whens.filter_map(|end| end.c.when());
        let then = whens.chain(first).chain([next_app]).min().unwrap();
        now = now.max(then);
        while let Some(entry) = wire.first_entry().filter(|e| e.key().0 <= now) {
            let (to, packet) = entry.remove();
            if to == 1 {
                let (segment, _) = Segment::read(&packet).unwrap();
                let fresh = ends[1].as_ref().is_none_or(|end| end.c.sent.upto() == 0);
                if segment.begins && fresh {
                    let (c, answer) = answers_to(opens.1, &segment, now);
                    ends[1] = Some(End::new(c, all.1));
                    begun = Some(answer);
                    continue;
                }
            }
            if let Some(end) = &mut ends[to] {
                end.hears(&packet, now);
            }
        }
        if now >= next_app {
            next_app = now + 1 + chance.below(app_every);
            for (who, end) in ends.iter_mut().enumerate() {
                if let Some(end) = end {
                    end.app(who, chance, now);
                }
            }
        }
    }
    unreachable_end(&ends)
}

#[allow(clippy::panic, reason = "the test is over")]
fn unreachable_end(ends: &[Option<End>; 2]) -> ! {
    for end in ends.iter().flatten() {
        std::eprintln!("read {} wrote {} {:#?}", end.read, end.wrote, end.c);
    }
    panic!("it has no end");
}

const PLAIN: (u32, u32) = (1 << 18, 1 << 18);

#[test]
fn a_good_way_loses_nothing() {
    let mut chance = Chance(31);
    let way = Way {
        takes: 10 * MS,
        ..Way::default()
    };
    let a = opens(&mut chance, (50_000, 443), PLAIN, 1460);
    let b = opens(&mut chance, (443, 50_000), PLAIN, 1460);
    let result = talk(&mut chance, &way, (a, b), (4 << 20, 1000), 2 * MS);
    assert_eq!(result.bytes, [4 << 20, 1000], "{result:?}");
    // 256 KiB in each 20 ms are 320 ms, and a beginning.
    assert!(result.time < SECOND, "{result:?}");
    // An answer for every second packet.
    assert!(result.went[1] < result.went[0], "{result:?}");
}

#[test]
fn whatever_the_way_does_it_all_arrives() {
    let mut chance = Chance(32);
    for n in 0..TIMES_ALL {
        let way = Way {
            loses: [0, 1, 10, 50, 200][chance.below(5) as usize],
            doubles: [0, 0, 20, 200][chance.below(4) as usize],
            late: [0, 0, 30, 300][chance.below(4) as usize],
            takes: [20, MS, 10 * MS, 100 * MS][chance.below(4) as usize],
            more: [1, MS, 20 * MS, 300 * MS][chance.below(4) as usize],
            cut: if chance.below(8) == 0 {
                let from = chance.below(SECOND);
                (from, from + chance.below(40 * SECOND))
            } else {
                (0, 0)
            },
        };
        let mut ring = || 1u32 << (12 + chance.below(8));
        let rings = ((ring(), ring()), (ring(), ring()));
        let mut longest = || [536, 1220, 1460, 8960][chance.below(4) as usize];
        let both = (longest(), longest());
        let a = opens(&mut chance, (50_000, 443), rings.0, both.0);
        let b = opens(&mut chance, (443, 50_000), rings.1, both.1);
        let mut many = || {
            let bits = chance.below(18);
            chance.below(1 << bits)
        };
        let all = (many(), many());
        let every = [MS, 50 * MS][chance.below(2) as usize];
        std::eprintln!("{n}: {way:?} {rings:?} {both:?} {all:?}");
        let result = talk(&mut chance, &way, (a, b), all, every);
        std::eprintln!("    {result:?}");
    }
}

#[test]
fn what_is_lost_costs_little() {
    let mut chance = Chance(33);
    // Reno's law has 12 packets a round trip for one lost in a hundred: 2.4 s.
    for (loses, late, limit) in [(10, 0, 3500), (50, 0, 9000), (0, 30, 1000)] {
        let way = Way {
            loses,
            late,
            takes: 10 * MS,
            more: 4 * MS,
            ..Way::default()
        };
        let a = opens(&mut chance, (50_000, 443), PLAIN, 1460);
        let b = opens(&mut chance, (443, 50_000), PLAIN, 1460);
        let all = 2 << 20;
        let result = talk(&mut chance, &way, (a, b), (all, 1000), 2 * MS);
        let more = (result.bytes[0] - all) * 1000 / all;
        std::eprintln!("{loses} {late}: {result:?}, {more} in 1000 again");
        assert!(more <= loses * 3 / 2 + 5, "{more}");
        assert!(result.time < limit * MS, "{result:?}");
    }
}

/// An open one, and the other's first number.
fn open(chance: &mut Chance, rings: (u32, u32), now: u64) -> (Connection, Start) {
    let a = opens(chance, (50_000, 443), rings, 1460);
    let mut c = Connection::new(a, now);
    let first = c.sends(now).unwrap().segment;
    assert!(c.sends(now).is_none() && first.begins);
    let b = opens(chance, (443, 50_000), PLAIN, 1460);
    let (other, answer) = answers_to(b, &first, now + MS);
    assert_eq!(c.hears(&answer, 0, now + MS), None);
    assert_eq!(c.stands(), Stands::Open);
    let answer = c.sends(now + MS).unwrap().segment;
    assert_eq!(answer.wants, Some(other.out.number(1)));
    (c, other.out)
}

/// Who knows nothing but the ports changes nothing, and is answered but a few
/// times.
#[test]
fn a_guess_changes_nothing() {
    let mut chance = Chance(34);
    for _ in 0..200 {
        let now = 50 * SECOND;
        let (mut c, theirs) = open(&mut chance, PLAIN, now);
        assert!(c.writes(5000, (false, false), now));
        while c.sends(now).is_some() {}
        let before = std::format!("{c:?}");
        let times = c.time(now);
        let mut answers = 0;
        let mut skipped = 0;
        for n in 0..500 {
            let mut segment = Segment {
                from: 443,
                to: 50_000,
                number: theirs.number(1),
                wants: Some(c.out.number(1)),
                window: 1000,
                options: Options {
                    times: Some((c.times.unwrap().recent, times)),
                    ..Options::default()
                },
                ..Segment::default()
            };
            segment.ends = chance.below(4) == 0;
            // One of them is wrong, and the others are as if they were known.
            match chance.below(6) {
                0 => segment.number = theirs.number(c.told + 1 + chance.below(1 << 30)),
                1 => segment.wants = Some(c.out.number(c.next + 1 + chance.below(1 << 30))),
                2 => segment.begins = true,
                3 => {
                    segment.resets = true;
                    segment.number = theirs.number(2 + chance.below(c.told + 1000));
                }
                4 => segment.options.times = Some((c.times.unwrap().recent.wrapping_sub(1), 0)),
                _ => segment.options.times = None,
            }
            assert_eq!(c.hears(&segment, chance.below(1000), now), None);
            while let Some(goes) = c.sends(now) {
                assert!(goes.segment.wants == Some(theirs.number(1)) && !goes.segment.resets);
                answers += 1;
            }
            // Each of them is answered, as long as there are answers, but a
            // reset for which there is no such place.
            let strays = segment.resets && c.into.count(segment.number, 1) >= Some(c.told);
            assert!(
                answers == 5 || strays || answers > n - skipped,
                "{segment:?}"
            );
            skipped += i32::from(strays);
        }
        assert_eq!(answers, 5);
        c.challenges = (now, 0);
        assert!(c.came == 1 && c.stands() == Stands::Open);
        // But for the count of answers it is as it was.
        let mut after = c.clone();
        after.challenges = (50 * SECOND, 0);
        let strip = |text: &str| text.split("challenges").next().unwrap().len();
        assert_eq!(strip(&std::format!("{after:?}")), strip(&before));
        // The right number, and it is over.
        let reset = Segment {
            from: 443,
            to: 50_000,
            number: theirs.number(1),
            resets: true,
            ..Segment::default()
        };
        assert_eq!(c.hears(&reset, 0, now), None);
        assert_eq!(c.stands(), Stands::Over(Why::Reset));
        assert!(c.sends(now).is_none() && c.when().is_none());
    }
}

fn runs(c: &mut Connection, mut now: u64, until: u64) -> (u64, Vec<(u64, Goes)>) {
    let mut all = Vec::new();
    while now < until {
        while let Some(goes) = c.sends(now) {
            all.push((now, goes));
        }
        let Some(when) = c.when() else {
            break;
        };
        assert!(when > now, "{c:?}");
        now = when.min(until);
    }
    (now, all)
}

#[test]
fn nobody_answers() {
    let mut chance = Chance(35);
    let now = 50 * SECOND;
    let a = opens(&mut chance, (50_000, 443), PLAIN, 1460);
    let mut c = Connection::new(a, now);
    let (end, went) = runs(&mut c, now, now + 1000 * SECOND);
    assert_eq!((end - now, went.len()), (120 * SECOND, 7));
    assert_eq!(c.stands(), Stands::Over(Why::Silent));
    assert!(went[2].1.segment.options.knows_pieces && !went[3].1.segment.options.knows_pieces);
    // Refused, if it is for this beginning.
    let mut c = Connection::new(a, now);
    let first = c.sends(now).unwrap().segment;
    let mut reset = Segment {
        from: 443,
        to: 50_000,
        wants: Some(first.number),
        resets: true,
        ..Segment::default()
    };
    assert!(c.hears(&reset, 0, now).is_none() && c.stands() == Stands::Begins);
    reset.wants = Some(first.number.wrapping_add(1));
    assert!(c.hears(&reset, 0, now).is_none() && c.stands() == Stands::Over(Why::Refused));
    // Somebody on the way says so, twice.
    let mut c = Connection::new(a, now);
    let first = c.sends(now).unwrap().segment.number;
    c.is_told_nobody(first.wrapping_add(1));
    c.is_told_nobody(first);
    assert_eq!(c.stands(), Stands::Begins);
    c.is_told_nobody(first);
    assert_eq!(c.stands(), Stands::Over(Why::Nobody));
    // It falls silent once it is open, with something under way.
    let (mut c, _) = open(&mut chance, PLAIN, now);
    assert!(c.writes(10, (false, false), now + MS));
    let (end, went) = runs(&mut c, now + MS, now + 4000 * SECOND);
    assert_eq!(c.stands(), Stands::Over(Why::Silent));
    // Once, twelve times again, and a reset.
    assert_eq!(went.len(), 14, "{went:?}");
    assert!(went[13].1.segment.resets);
    let took = (end - now) / SECOND;
    assert!((200..=400).contains(&took), "{took}");
    // And with nothing under way it is never over by itself.
    let (mut c, _) = open(&mut chance, PLAIN, now);
    assert_eq!(c.when(), None);
    c.asks_every(Some(60 * SECOND));
    let (end, went) = runs(&mut c, now + MS, now + 4000 * SECOND);
    assert_eq!(c.stands(), Stands::Over(Why::Silent));
    assert_eq!((went.len(), (end - now) / SECOND), (9, 140), "{went:?}");
    assert_eq!(went[0].1.segment.number, c.out.number(0));
}

#[test]
fn a_shut_window_is_asked() {
    let mut chance = Chance(36);
    let now = 50 * SECOND;
    let (mut c, theirs) = open(&mut chance, PLAIN, now);
    assert!(c.writes(3000, (false, false), now + MS));
    let (_, went) = runs(&mut c, now + MS, now + 2 * MS);
    assert_eq!(went.len(), 3);
    let says = |c: &Connection, window: u16, at: u64| Segment {
        from: 443,
        to: 50_000,
        number: theirs.number(1),
        wants: Some(c.out.number(3001)),
        window,
        options: Options {
            times: Some((c.times.unwrap().recent, c.time(at))),
            ..Options::default()
        },
        ..Segment::default()
    };
    let at = now + 10 * MS;
    let shut = says(&c, 0, at);
    let _ = c.hears(&shut, 0, at);
    assert!(c.writes(9000, (false, false), at) && c.sends(at).is_none());
    let mut now = at;
    for n in 0..30u32 {
        let (then, went) = runs(&mut c, now, now + 61 * SECOND);
        let (asked, goes) = went[0];
        // No byte goes, and the number is one that makes it answer.
        assert_eq!(goes.bytes, (0, 0), "{n}");
        assert_eq!(goes.segment.number, c.out.number(3000));
        assert!(asked - now <= 60 * SECOND);
        let _ = c.hears(&shut_at(&shut, c.time(then)), 0, then);
        while c.sends(then).is_some() {}
        now = then;
    }
    assert_eq!(c.stands(), Stands::Open);
    // It opens: for less than a packet it waits, and for more it goes.
    let wide = says(&c, 1000, now);
    let _ = c.hears(&wide, 0, now);
    let goes = c.sends(now).unwrap();
    assert_eq!(goes.bytes, (3000, 4448));
}

fn shut_at(shut: &Segment, echo: u32) -> Segment {
    let mut shut = *shut;
    let (time, _) = shut.options.times.unwrap();
    shut.options.times = Some((time, echo));
    shut
}

#[test]
fn what_an_app_says_is_checked() {
    let mut chance = Chance(37);
    let now = 50 * SECOND;
    let (mut c, theirs) = open(&mut chance, (4096, 4096), now);
    assert!(!c.writes(4097, (false, false), now));
    assert!(c.writes(4096, (false, false), now));
    assert!(!c.writes(4095, (false, false), now));
    assert!(!c.reads(1));
    // The ring is filled to its last byte, and no further.
    for (count, takes) in [(1, Some(4096)), (4097, None)] {
        let more = says(&c, theirs, (count, 1), now);
        let took = c.hears(&more, 5000, now).map(|takes| takes.bytes.1);
        assert_eq!((took, c.came()), (takes, 4096));
    }
    assert!(!c.reads(4097) && c.reads(1));
    let more = says(&c, theirs, (4097, 1), now);
    assert!(c.hears(&more, 5000, now).is_none() && c.reads(4096));
    assert!(c.writes(4096, (true, false), now));
    assert!(!c.writes(4097, (true, false), now));
    // It leaves, and what still comes is answered by a reset.
    while c.sends(now).is_some() {}
    c.leaves(now);
    assert_eq!(c.stands(), Stands::Open);
    let data = Segment {
        from: 443,
        to: 50_000,
        number: theirs.number(4097),
        wants: Some(c.out.number(1)),
        window: 100,
        options: Options {
            times: Some((c.times.unwrap().recent, 0)),
            ..Options::default()
        },
        ..Segment::default()
    };
    assert_eq!(c.hears(&data, 10, now), None);
    assert_eq!(c.stands(), Stands::Over(Why::Dropped));
    let reset = c.sends(now).unwrap().segment;
    assert!(reset.resets && reset.number == c.out.number(c.next));
    assert!(c.sends(now).is_none());
}

/// What the other end says: a count of its own, one of ours, and the time.
fn says(c: &Connection, theirs: Start, (count, wants): (u64, u64), at: u64) -> Segment {
    Segment {
        from: 443,
        to: 50_000,
        number: theirs.number(count),
        wants: Some(c.out.number(wants)),
        window: 1000,
        options: Options {
            times: Some((c.times.unwrap().recent, c.time(at))),
            ..Options::default()
        },
        ..Segment::default()
    }
}

#[test]
fn who_left_waits_for_the_end_but_not_for_ever() {
    let mut chance = Chance(38);
    let start = 50 * SECOND;
    let (mut c, theirs) = open(&mut chance, PLAIN, start);
    assert!(c.writes(10, (false, false), start));
    c.leaves(start);
    let goes = c.sends(start).unwrap();
    assert!(goes.segment.ends && goes.bytes == (0, 10));
    // As long as it isn't answered the long timer counts, and not the minute.
    let (now, _) = runs(&mut c, start, start + 100 * SECOND);
    assert_eq!(c.stands(), Stands::Open);
    let answer = says(&c, theirs, (1, 12), now);
    assert!(c.hears(&answer, 0, now).is_none() && c.stands() == Stands::Open);
    let (end, went) = runs(&mut c, now, now + 1000 * SECOND);
    assert_eq!(end - now, 60 * SECOND);
    assert!(went.len() == 1 && went[0].1.segment.resets);
    // With the other's end it is done, and keeps its port.
    let (mut c, theirs) = open(&mut chance, PLAIN, start);
    c.leaves(start);
    assert!(c.sends(start).unwrap().segment.ends);
    let mut answer = says(&c, theirs, (1, 2), start + MS);
    answer.ends = true;
    assert!(c.hears(&answer, 0, start + MS).is_none());
    assert!(c.stands() == Stands::Over(Why::Done) && c.keeps_its_port());
    let last = c.sends(start + MS).unwrap().segment;
    assert_eq!(last.wants, Some(theirs.number(2)));
    assert!(c.sends(start + MS).is_none());
    // If the other ended first a reset in place of the last answer is no fault.
    let (mut c, theirs) = open(&mut chance, PLAIN, start);
    let mut end = says(&c, theirs, (1, 1), start + MS);
    end.ends = true;
    assert!(c.hears(&end, 0, start + MS).is_none() && c.is_all());
    c.leaves(start + MS);
    assert!(c.sends(start + MS).unwrap().segment.ends);
    let mut reset = says(&c, theirs, (2, 2), start + 2 * MS);
    (reset.resets, reset.wants) = (true, None);
    let _ = c.hears(&reset, 0, start + 2 * MS);
    assert!(c.stands() == Stands::Over(Why::Done) && !c.keeps_its_port());
}

/// What goes again though the first had only been late: the window is as it
/// was, and nothing more goes again.
#[test]
fn a_late_answer_takes_the_loss_back() {
    let mut chance = Chance(39);
    let start = 50 * SECOND;
    let (mut c, theirs) = open(&mut chance, PLAIN, start);
    let wide = Segment {
        window: 60_000,
        ..says(&c, theirs, (1, 1), start)
    };
    let _ = c.hears(&wide, 0, start);
    assert!(c.writes(10 * 1448, (false, false), start));
    let (_, went) = runs(&mut c, start, start + 1);
    assert_eq!(went.len(), 10);
    let window = c.pace.window();
    // For so long that one of them went again.
    let (now, went) = runs(&mut c, start + 1, start + 300 * MS);
    assert!(!went.is_empty() && c.pace.window() < window);
    let mut late = says(&c, theirs, (1, 1 + 1448), now);
    late.options.times = Some((c.times.unwrap().recent, c.time(start)));
    let _ = c.hears(&late, 0, now);
    assert_eq!(c.pace.window().max(window), c.pace.window());
    assert!(c.sends(now).is_none(), "nothing goes again");
}

/// C-TCP-1: a connection is as large as it is, whatever the other end does.
#[test]
fn how_large_one_is() {
    let size = core::mem::size_of::<Connection>();
    std::eprintln!("size {size}");
    assert!(size <= 3400, "{size}");
}

#[test]
fn what_is_left_answers_for_a_minute() {
    let mut chance = Chance(40);
    let start = 50 * SECOND;
    let (mut c, theirs) = open(&mut chance, PLAIN, start);
    c.leaves(start);
    assert!(c.sends(start).unwrap().segment.ends);
    let mut end = says(&c, theirs, (1, 2), start + MS);
    end.ends = true;
    assert!(c.hears(&end, 0, start + MS).is_none() && c.keeps_its_port());
    let last = c.sends(start + MS).unwrap().segment;
    let now = start + MS;
    let mut left = Left::of(&c, now);
    assert!(core::mem::size_of::<Left>() <= 40);
    // What it says is what the connection said last, but for the window.
    let answer = left.hears(&end, 0, now).unwrap();
    assert_eq!((answer.number, answer.wants), (last.number, last.wants));
    assert_eq!(
        (answer.options, answer.from, answer.to),
        (last.options, last.from, last.to)
    );
    assert_eq!(answer.window, 0);
    // Neither an answer nor a reset is answered, and no more than five.
    let mut reset = says(&c, theirs, (2, 2), now);
    assert_eq!(left.hears(&reset, 0, now), None);
    assert!(left.hears(&reset, 1, now).is_some());
    reset.resets = true;
    assert_eq!(left.hears(&reset, 0, now), None);
    let all = (0..100).filter(|_| left.hears(&end, 0, now).is_some());
    assert_eq!(all.count(), 3);
    assert!(left.hears(&end, 0, now + SECOND).is_some());
    // Each end that comes begins the minute anew, and nothing else does.
    assert!(!left.is_over(now + SECOND + KEPT - MS) && left.is_over(now + SECOND + KEPT));
    let data = says(&c, theirs, (1, 2), now);
    assert!(left.hears(&data, 9, now + 30 * SECOND).is_some());
    assert!(left.is_over(now + SECOND + KEPT));
}

#[test]
fn a_beginning_that_was_lost_begins_slowly() {
    let mut chance = Chance(42);
    let now = 50 * SECOND;
    let a = opens(&mut chance, (50_000, 443), PLAIN, 1460);
    let mut c = Connection::new(a, now);
    assert!(c.sends(now).is_some());
    let again = now + SECOND;
    let first = c.sends(again).unwrap().segment;
    let b = opens(&mut chance, (443, 50_000), PLAIN, 1460);
    let (_, answer) = answers_to(b, &first, again);
    let _ = c.hears(&answer, 0, again + MS);
    let packet = c.longest;
    assert_eq!(c.pace.window(), packet);
    // It doubles from there, as it does from the beginning.
    for (upto, window) in [(1, 2), (3, 4), (7, 8)] {
        let now = again + upto * 10 * MS;
        let upto = (upto * packet, (2 * upto + 1) * packet);
        c.pace.grows(c.pace.window(), upto, (now, None, MS));
        assert_eq!(c.pace.window(), window * packet);
    }
}

#[test]
fn a_window_is_not_taken_back_by_the_same_answer() {
    let mut chance = Chance(43);
    let now = 50 * SECOND;
    let (mut c, theirs) = open(&mut chance, PLAIN, now);
    let hears = |c: &mut Connection, count, window| {
        let segment = Segment {
            window,
            ..says(c, theirs, (count, 1), now)
        };
        let _ = c.hears(&segment, 0, now);
        c.edge - 1
    };
    // What stood beside the beginning is older than all.
    assert_eq!(hears(&mut c, 1, 100), 100 << c.shift_out);
    assert_eq!(hears(&mut c, 1, 40_000), 40_000 << c.shift_out);
    assert_eq!(hears(&mut c, 1, 39_000), 40_000 << c.shift_out);
}

/// The first of ten packets is missing, and goes again. Then an answer comes
/// that says by its time whether it was to the first one or to the second.
#[test]
fn the_time_says_whether_it_was_lost() {
    let mut chance = Chance(44);
    for was_lost in [false, true] {
        let start = 50 * SECOND;
        let (mut c, theirs) = open(&mut chance, PLAIN, start);
        let wide = |segment| Segment {
            window: 60_000,
            ..segment
        };
        let _ = c.hears(&wide(says(&c, theirs, (1, 1), start)), 0, start);
        let packet = c.longest;
        assert!(c.writes(20 * packet, (false, false), start));
        while c.sends(start).is_some() {}
        let window = c.pace.window();
        let now = start + 5 * MS;
        let mut some = wide(says(&c, theirs, (1, 1), start));
        let piece = (c.out.number(1 + packet), c.out.number(1 + 6 * packet));
        some.options.pieces[0] = Some(piece);
        let _ = c.hears(&some, 0, now);
        let goes = c.sends(now).unwrap();
        assert_eq!(goes.bytes, (0, packet));
        assert!(c.pace.repairs() && c.mends.is_some());
        while c.sends(now).is_some() {}
        // In the same millisecond as the second one, or in that of the first.
        let echo = if was_lost { now } else { start };
        let upto = if was_lost { 10 } else { 7 };
        let mut all = wide(says(&c, theirs, (1, 1 + upto * packet), echo));
        let later = now + 5 * MS;
        let _ = c.hears(&all, 0, later);
        if was_lost {
            assert!(c.pace.window() < window, "{}", c.pace.window());
        } else {
            assert!(c.pace.window() >= window && !c.pace.repairs());
            assert!(c.mends.is_none() && c.sent.first_lost().is_none());
        }
        // That is settled then: nothing takes it back any more.
        let is = c.pace.window();
        c.pace.was_none();
        assert!(c.pace.window() == is, "{was_lost}");
        let end = c.next;
        all.wants = Some(c.out.number(end));
        let _ = c.hears(&all, 0, later);
        assert!(!c.under_way());
    }
}

#[test]
fn long_packets_that_vanish_become_shorter() {
    let mut chance = Chance(45);
    let now = 50 * SECOND;
    let (mut c, _) = open(&mut chance, PLAIN, now);
    assert!(c.writes(5000, (false, false), now));
    let (_, went) = runs(&mut c, now, now + 20 * SECOND);
    let longest = |went: &[(u64, Goes)]| {
        let all = went.iter().map(|(_, goes)| goes.bytes.1 - goes.bytes.0);
        all.max().unwrap()
    };
    let (early, late): (Vec<_>, Vec<_>) = went.iter().partition(|(at, _)| *at < now + 500 * MS);
    assert_eq!((longest(&early), longest(&late)), (1448, 1208));
    assert_eq!(c.pace.window(), 1208);
}

/// Nothing is heard for so long that all goes again. What was lost is then
/// counted once: with the first answer it grows from one packet.
#[test]
fn after_a_long_silence_it_begins_slowly() {
    let mut chance = Chance(46);
    let start = 50 * SECOND;
    let (mut c, theirs) = open(&mut chance, PLAIN, start);
    let packet = c.longest;
    assert!(c.writes(10 * packet, (false, false), start));
    let mut now = start;
    while c.tries == 0 {
        (now, _) = runs(&mut c, now, now + 10 * MS);
    }
    assert_eq!(c.pace.window(), packet);
    for come in [1, 3, 7] {
        let answer = says(&c, theirs, (1, 1 + come * packet), now);
        now += MS;
        let window = c.pace.window();
        let _ = c.hears(&answer, 0, now);
        assert!(c.pace.window() > window && !c.pace.repairs(), "{come}");
        while c.sends(now).is_some() {}
    }
}

/// The shorter of both is the longest, but no shorter than what every network
/// carries.
#[test]
fn the_other_end_says_how_long() {
    let mut chance = Chance(47);
    let now = 50 * SECOND;
    for (theirs, want) in [
        (Some(9000), 1448),
        (Some(1000), 988),
        (Some(1), 524),
        (None, 524),
    ] {
        let mut c = Connection::new(opens(&mut chance, (50_000, 443), PLAIN, 1460), now);
        let first = c.sends(now).unwrap().segment;
        let b = opens(&mut chance, (443, 50_000), PLAIN, 1460);
        let (_, mut answer) = answers_to(b, &first, now);
        answer.options.longest = theirs;
        let _ = c.hears(&answer, 0, now + MS);
        assert_eq!((c.stands(), c.longest), (Stands::Open, want));
    }
}

/// The end comes before what goes before it.
#[test]
fn an_end_that_comes_early_is_remembered() {
    let mut chance = Chance(48);
    let now = 50 * SECOND;
    let (mut c, theirs) = open(&mut chance, PLAIN, now);
    let second = says(&c, theirs, (101, 1), now);
    assert!(c.hears(&second, 100, now).is_some());
    let mut end = says(&c, theirs, (201, 1), now);
    end.ends = true;
    assert!(c.hears(&end, 0, now).is_none());
    assert!(c.hears(&says(&c, theirs, (1, 1), now), 100, now).is_some());
    let last = c.sends(now).unwrap().segment;
    assert_eq!(last.wants, Some(theirs.number(202)));
}

/// An end before what came already is none.
#[test]
fn an_end_before_others_bytes_is_none() {
    let mut chance = Chance(49);
    let now = 50 * SECOND;
    for (upto, at) in [(1, 201), (401, 201)] {
        let (mut c, theirs) = open(&mut chance, PLAIN, now);
        if upto > 1 {
            assert!(c.hears(&says(&c, theirs, (1, 1), now), 400, now).is_some());
        } else {
            assert!(c
                .hears(&says(&c, theirs, (301, 1), now), 100, now)
                .is_some());
        }
        let mut end = says(&c, theirs, (at, 1), now);
        end.ends = true;
        let _ = c.hears(&end, 0, now);
        assert_eq!(c.their_end, None);
    }
}

/// Who says the end first keeps the port: said, and not only wanted.
#[test]
fn who_ends_first_keeps_the_port() {
    let mut chance = Chance(50);
    let now = 50 * SECOND;
    for first in [false, true] {
        let (mut c, theirs) = open(&mut chance, PLAIN, now);
        assert!(c.writes(10, (false, false), now));
        while c.sends(now).is_some() {}
        c.leaves(now);
        if first {
            assert!(c.sends(now).unwrap().segment.ends);
        }
        let mut end = says(&c, theirs, (1, 11), now);
        end.ends = true;
        let _ = c.hears(&end, 0, now);
        let _ = c.sends(now);
        end = says(&c, theirs, (2, 12), now);
        let _ = c.hears(&end, 0, now);
        assert_eq!(c.keeps_its_port(), first);
    }
}

#[test]
fn after_a_pause_it_begins_anew() {
    let mut chance = Chance(51);
    let mut now = 50 * SECOND;
    let (mut c, theirs) = open(&mut chance, PLAIN, now);
    let packet = c.longest;
    let mut wrote = 0;
    for pause in [0, 0, 0, 0, 10 * SECOND] {
        now += pause;
        let window = c.pace.window();
        wrote += window;
        assert!(c.writes(wrote, (false, false), now));
        assert!(c.sends(now).is_some());
        let first = 10 * packet;
        assert_eq!(c.pace.window(), if pause > 0 { first } else { window });
        while c.sends(now).is_some() {}
        now += MS;
        let mut answer = says(&c, theirs, (1, 1 + wrote), now);
        answer.window = 60_000;
        answer.wants = Some(c.out.number(c.next));
        let _ = c.hears(&answer, 0, now);
    }
}

#[test]
fn pieces_that_cannot_be_count_for_nothing() {
    let mut chance = Chance(52);
    let now = 50 * SECOND;
    let (mut c, theirs) = open(&mut chance, PLAIN, now);
    let packet = c.longest;
    assert!(c.writes(10 * packet, (false, false), now));
    while c.sends(now).is_some() {}
    let end = c.next;
    for (from, upto) in [
        (1 + 2 * packet, end + 1),
        (1 + packet, 1 + 3 * packet),
        (1, 1 + 4 * packet),
        (1 + 5 * packet, 1 + 4 * packet),
        (1 + 5 * packet, 1 + 5 * packet),
    ] {
        let mut some = says(&c, theirs, (1, 1 + packet), now);
        some.options.pieces[0] = Some((c.out.number(from), c.out.number(upto)));
        let _ = c.hears(&some, 0, now + MS);
        assert_eq!(c.sent.on_the_way(end), end - 1 - packet, "{from} {upto}");
        assert!(!c.sent.has_gaps());
    }
}

/// The last byte of all that there is says so, and nothing else does.
#[test]
fn the_last_one_pushes() {
    let mut chance = Chance(53);
    let now = 50 * SECOND;
    let (mut c, _) = open(&mut chance, PLAIN, now);
    assert!(c.writes(3 * c.longest, (false, false), now));
    let mut pushes = || c.sends(now).map(|goes| goes.segment.pushes);
    let all: [_; 4] = core::array::from_fn(|_| pushes());
    assert_eq!(all, [Some(false), Some(false), Some(true), None]);
    c.leaves(now);
    let end = c.sends(now).unwrap().segment;
    assert!(end.ends && !end.pushes);
}

/// RFC 2018: the piece that came last is the first, and with times there are
/// three.
#[test]
fn what_came_early_is_said() {
    let mut chance = Chance(54);
    let now = 50 * SECOND;
    let (mut c, theirs) = open(&mut chance, PLAIN, now);
    for at in [2000, 8000, 4000, 6000] {
        assert!(c.hears(&says(&c, theirs, (at, 1), now), 100, now).is_some());
        // At once, and also what came already.
        assert_eq!(c.owes, Owes::Now);
    }
    let said = c.sends(now).unwrap().segment;
    let is = |at| Some((theirs.number(at), theirs.number(at + 100)));
    assert_eq!(
        said.options.pieces,
        [is(6000), is(4000), is(8000), None],
        "{said:?}"
    );
    assert_eq!(said.wants, Some(theirs.number(1)));
    let (mut c, theirs) = open(&mut chance, PLAIN, now);
    for (owes, comes) in [
        (Owes::By(now + HELD), true),
        (Owes::Now, false),
        (Owes::Now, false),
    ] {
        let takes = c.hears(&says(&c, theirs, (1, 1), now), 100, now);
        assert_eq!((c.owes, takes.is_some()), (owes, comes));
        if owes == Owes::Now {
            assert!(c.sends(now).is_some());
        }
    }
}

/// RFC 1191: only for what is under way, and never shorter than every way has
/// to take.
#[test]
fn somebody_on_the_way_says_it_is_too_long() {
    let mut chance = Chance(55);
    let now = 50 * SECOND;
    let (mut c, _) = open(&mut chance, PLAIN, now);
    assert!(c.writes(5 * 1448, (false, false), now));
    while c.sends(now).is_some() {}
    for count in [0, c.next, c.next + 1000] {
        c.is_told_too_long(c.out.number(count), 1300);
        assert_eq!(c.longest, 1448);
    }
    for (says, is) in [(1400, 1388), (100, 1228)] {
        c.is_told_too_long(c.out.number(1), says);
        assert_eq!(c.longest, is);
        assert_eq!(c.sends(now).unwrap().bytes, (0, is));
        c.is_told_too_long(c.out.number(1), 1450);
        assert_eq!(c.longest, is);
    }
    c.pace.stops(false, 0);
    assert_eq!(c.pace.window(), c.longest);
}

/// An app that says that more comes has it wait, but not for long.
#[test]
fn more_is_waited_for() {
    let mut chance = Chance(56);
    let now = 50 * SECOND;
    let (mut c, _) = open(&mut chance, PLAIN, now);
    assert!(c.writes(100, (false, true), now));
    let (_, went) = runs(&mut c, now, now + 210 * MS);
    let went: Vec<_> = went
        .iter()
        .map(|(at, goes)| (at - now, goes.bytes))
        .collect();
    assert_eq!(went, [(200 * MS, (0, 100))]);
}

/// A sign of life is asked for so long after the last that came.
#[test]
fn silence_begins_with_the_last_that_came() {
    let mut chance = Chance(57);
    let start = 50 * SECOND;
    let (mut c, theirs) = open(&mut chance, PLAIN, start);
    c.asks_every(Some(100 * SECOND));
    let now = start + 50 * SECOND;
    assert!(c.writes(100, (false, false), now));
    assert!(c.sends(now).is_some());
    assert_eq!(c.asks_at(), None);
    let later = now + 10 * MS;
    let _ = c.hears(&says(&c, theirs, (1, 101), now), 0, later);
    assert_eq!(c.asks_at(), Some(later + 100 * SECOND));
}

/// An answer to an older beginning of the same ports: it is to be forgotten
/// there. And so many strange ones are answered each second.
#[test]
fn an_older_ones_answer_is_reset() {
    let mut chance = Chance(58);
    let now = 50 * SECOND;
    let mut c = Connection::new(opens(&mut chance, (50_000, 443), PLAIN, 1460), now);
    let first = c.sends(now).unwrap().segment;
    let b = opens(&mut chance, (443, 50_000), PLAIN, 1460);
    let (_, mut answer) = answers_to(b, &first, now);
    answer.wants = Some(77);
    for second in 0..3 {
        let now = now + second * SECOND;
        let many = (0..20).filter(|_| {
            let _ = c.hears(&answer, 0, now);
            let went = c.sends(now);
            went.is_some_and(|goes| goes.segment.resets && goes.segment.number == 77)
        });
        assert_eq!(many.count(), 5, "{second}");
    }
    assert_eq!(c.stands(), Stands::Begins);
}

/// The window is shut and nobody is there any more: it isn't asked for ever.
#[test]
fn a_shut_window_of_nobody() {
    let mut chance = Chance(59);
    let now = 50 * SECOND;
    let (mut c, theirs) = open(&mut chance, PLAIN, now);
    let mut shut = says(&c, theirs, (1, 1), now);
    shut.window = 0;
    let _ = c.hears(&shut, 0, now);
    assert!(c.writes(100, (false, false), now));
    let (end, went) = runs(&mut c, now, now + 4000 * SECOND);
    assert_eq!(c.stands(), Stands::Over(Why::Silent));
    assert!(went.len() <= 20 && end < now + 1000 * SECOND, "{end}");
}

/// Each sign of life begins the count anew.
#[test]
fn who_is_asked_and_answers_lives() {
    let mut chance = Chance(60);
    let mut now = 50 * SECOND;
    let (mut c, theirs) = open(&mut chance, PLAIN, now);
    c.asks_every(Some(60 * SECOND));
    for _ in 0..20 {
        // Two are lost, and the third is answered.
        (now, _) = runs(&mut c, now, now + 81 * SECOND);
        assert_eq!((c.stands(), c.asked), (Stands::Open, 3));
        let _ = c.hears(&says(&c, theirs, (1, 1), now), 0, now);
        assert_eq!(c.asked, 0);
    }
}

/// Who left waits so long for the other's end only once its own has come.
#[test]
fn an_end_that_goes_again_is_waited_for() {
    let mut chance = Chance(61);
    let now = 50 * SECOND;
    let (mut c, theirs) = open(&mut chance, PLAIN, now);
    assert!(c.writes(10, (false, false), now));
    c.leaves(now);
    assert!(c.sends(now).unwrap().segment.ends);
    let _ = c.hears(&says(&c, theirs, (1, 11), now), 0, now);
    assert_eq!(c.left_at(), None);
    let _ = c.hears(&says(&c, theirs, (1, 12), now), 0, now);
    assert!(c.left_at().is_some());
}

#[test]
fn who_leaves_before_it_began_is_dropped() {
    let mut chance = Chance(62);
    let now = 50 * SECOND;
    let mut c = Connection::new(opens(&mut chance, (50_000, 443), PLAIN, 1460), now);
    assert!(c.sends(now).is_some());
    c.leaves(now);
    assert_eq!(c.stands(), Stands::Over(Why::Dropped));
    assert!(c.sends(now).is_none() && c.when().is_none());
}

/// Who left isn't kept by somebody who takes nothing, however alive they are.
#[test]
fn who_left_does_not_wait_for_a_shut_window() {
    let mut chance = Chance(63);
    let start = 50 * SECOND;
    for leaves in [false, true] {
        let (mut c, theirs) = open(&mut chance, PLAIN, start);
        let mut shut = says(&c, theirs, (1, 1), start);
        shut.window = 0;
        let _ = c.hears(&shut, 0, start);
        assert!(c.writes(100, (false, false), start));
        let mut now = start + 10 * SECOND;
        let _ = runs(&mut c, start, now);
        if leaves {
            c.leaves(now);
        }
        while now < start + 300 * SECOND && c.stands() == Stands::Open {
            let (then, went) = runs(&mut c, now, now + SECOND);
            if !went.is_empty() {
                let _ = c.hears(&shut_at(&shut, c.time(then)), 0, then);
            }
            now = then;
        }
        let over = matches!(c.stands(), Stands::Over(Why::Dropped));
        assert_eq!(over, leaves);
        if leaves {
            assert_eq!((now - start) / SECOND, 70);
        }
    }
}
