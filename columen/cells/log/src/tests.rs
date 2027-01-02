//! The log against plain lists, and its client against the log.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]
extern crate std;

use super::*;
use crate::calls::{Severity, EPOCH_AT, MOST_TEXT};
use crate::client::{No, Reads, Says};
use columen_abi::{Error as Status, MessageInfo, SlotAddr};
use columen_rt::badge::ALL_RIGHTS;
use columen_rt::buffer::{Buffer, WORDS as BUFFER_WORDS};
use columen_rt::cap::Cap;
use columen_rt::record::{write, Given, Places, Record};
use columen_rt::slots::Slots;
use columen_rt::start::{Service, Serving};
use columen_rt::Registers;
use core::sync::atomic::{AtomicU64, Ordering};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::string::{String, ToString};
use std::vec::Vec;
use std::{assert, assert_eq, vec};

fn log(epoch: u64) -> Log<'static> {
    let rows = vec![Row::new(7); ENTRIES].leak();
    Log::over(epoch, rows, vec![0; ALL_RINGS].leak()).unwrap()
}

/// The badge of start `start` of entry `entry`.
fn badge(start: u64, entry: u64, rights: u32) -> InstanceBadge {
    InstanceBadge::new(start << ENTRY_BITS | entry, rights).unwrap()
}

fn request(who: InstanceBadge, label: u16, said: &[u64]) -> Request {
    let mut words = [0; ASKED];
    words[..said.len()].copy_from_slice(said);
    Request {
        who,
        label,
        count: said.len(),
        words,
        caps: 0,
    }
}

fn about(length: usize, lost: u32) -> About {
    About {
        severity: Severity::Note,
        length: length as u8,
        lost,
    }
}

/// The words of a line whose bytes are all `byte`.
fn line(length: usize, byte: u8, code: u64, lost: u32) -> Vec<u64> {
    let mut words = vec![about(length, lost).raw(), code];
    let bytes = vec![byte; length];
    for part in bytes.chunks(8) {
        let mut word = [0; 8];
        word[..part.len()].copy_from_slice(part);
        words.push(u64::from_le_bytes(word));
    }
    words
}

struct Dice(u64);

impl Dice {
    fn throw(&mut self, sides: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % sides
    }
}

const READER: u32 = MAY_READ;

fn read(log: &mut Log<'_>, entry: u64, from: u64) -> Option<Vec<u64>> {
    let answer = log.handle(&request(badge(0, 1, READER), READ, &[entry, from]), 0);
    match answer.label {
        DONE => Some(answer.words().to_vec()),
        NOTHING => {
            assert_eq!(answer.words(), []);
            None
        }
        other => panic!("{other}"),
    }
}

fn bounds(log: &mut Log<'_>, entry: u64) -> Vec<u64> {
    let answer = log.handle(&request(badge(0, 1, READER), BOUNDS, &[entry]), 0);
    assert_eq!(answer.label, DONE);
    answer.words().to_vec()
}

/// What a ring should hold.
#[derive(Default)]
struct Model {
    lines: VecDeque<(u64, Vec<u64>)>,
    used: usize,
    next: u64,
    pushed: u64,
    lost: u64,
}

#[test]
fn rings_are_as_plain_lists() {
    const EPOCH: u64 = 3;
    let first = EPOCH << EPOCH_AT;
    let mut log = log(EPOCH);
    let mut dice = Dice(0x1234_5678_9abc_def1);
    let mut models: Vec<Model> = (0..ENTRIES).map(|_| Model::default()).collect();
    for now in 0..60_000u64 {
        // Mostly a few of them, so that rings fill up.
        let entry = match dice.throw(4) {
            0 => dice.throw(ENTRIES as u64),
            _ => [0, 5, 31][dice.throw(3) as usize],
        };
        let model = &mut models[entry as usize];
        if dice.throw(5) != 0 {
            let length = match dice.throw(4) {
                0 => [0, 1, 7, 8, 9, 223, 224][dice.throw(7) as usize],
                _ => dice.throw(MOST_TEXT as u64 + 1) as usize,
            };
            let lost = [0, 0, 0, 5][dice.throw(4) as usize];
            let said = line(length, dice.throw(256) as u8, dice.throw(u64::MAX), lost);
            let rights = [0, MAY_READ, ALL_RIGHTS][dice.throw(3) as usize];
            let who = badge(1 + dice.throw(9), entry, rights);
            let answer = log.handle(&request(who, SAY, &said), now);
            assert_eq!((answer.label, answer.words()), (DONE, &[EPOCH][..]));
            let size = said.len() + 2;
            while model.used + size > RING {
                let (_, gone) = model.lines.pop_front().unwrap();
                model.used -= gone.len() - 1;
                model.pushed += 1;
            }
            let number = first + model.next;
            let mut told = vec![number, now, who.number()];
            told.extend(&said);
            assert_eq!(told.len(), size + 1);
            model.lines.push_back((number, told));
            model.used += size;
            model.next += 1;
            model.lost += u64::from(lost);
        } else {
            let oldest = model.lines.front().map_or(first + model.next, |l| l.0);
            let has = [oldest, first + model.next, model.pushed, model.lost];
            assert_eq!(bounds(&mut log, entry), has);
            let from = match dice.throw(5) {
                0 => 0,
                1 => u64::MAX,
                _ => (oldest + dice.throw(80)).saturating_sub(2),
            };
            let is = model.lines.iter().find(|l| l.0 >= from);
            let is = is.map(|l| l.1.clone());
            assert_eq!(read(&mut log, entry, from), is);
        }
    }
    // Everything there is, one after the other, and no more.
    for (entry, model) in models.iter().enumerate() {
        let mut from = 0;
        for (number, told) in &model.lines {
            assert_eq!(read(&mut log, entry as u64, from).as_ref(), Some(told));
            from = number + 1;
        }
        assert_eq!(read(&mut log, entry as u64, from), None);
    }
    assert!(models[5].pushed > 1000 && models[5].used > RING - 40);
}

#[test]
fn who_says_too_much_pushes_out_its_own() {
    let mut log = log(1);
    for entry in 0..ENTRIES as u64 {
        log.handle(&request(badge(1, entry, 0), SAY, &line(20, 1, entry, 0)), 9);
    }
    // Two instances of one entry, whatever they may do.
    for n in 0..5_000 {
        let who = badge(1 + n % 2, 4, [0, ALL_RIGHTS][n as usize % 2]);
        log.handle(&request(who, SAY, &line(200, 2, n, 0)), 10);
    }
    for entry in (0..ENTRIES as u64).filter(|n| *n != 4) {
        let told = read(&mut log, entry, 0).unwrap();
        assert_eq!((told[1], told[2], told[4]), (9, 1 << 5 | entry, entry));
        assert_eq!(bounds(&mut log, entry)[2], 0);
    }
    let [oldest, next, pushed, _] = bounds(&mut log, 4)[..] else {
        panic!();
    };
    assert_eq!((next - oldest + pushed, pushed > 4_000), (5_001, true));
    // The gap can be seen.
    assert_eq!(read(&mut log, 4, 1 << EPOCH_AT).unwrap()[0], oldest);
}

#[test]
fn what_is_no_request_changes_nothing() {
    let mut log = log(1);
    let who = badge(1, 3, ALL_RIGHTS);
    log.handle(&request(who, SAY, &line(9, 1, 1, 0)), 1);
    let rows = log.rows.to_vec();
    let words = log.words.to_vec();
    let mut refused = |asked: Request| {
        let answer = log.handle(&asked, 2);
        assert_eq!(
            (answer.label, answer.words()),
            (REFUSED, &[][..]),
            "{asked:?}"
        );
        assert!(log.rows == rows && log.words == words);
    };
    let good = line(9, 1, 1, 0);
    for label in (4..20).chain([0, u16::MAX]) {
        refused(request(who, label, &good));
    }
    // No instance, one that may not, and a capability too many.
    refused(request(badge(0, 3, ALL_RIGHTS), SAY, &good));
    for rights in [0, ALL_RIGHTS & !MAY_READ] {
        refused(request(badge(1, 3, rights), READ, &[3, 0]));
        refused(request(badge(1, 3, rights), BOUNDS, &[3]));
    }
    for asked in [
        request(who, SAY, &good),
        request(who, READ, &[3, 0]),
        request(who, BOUNDS, &[3]),
    ] {
        refused(Request { caps: 1, ..asked });
        for count in (0..=240).filter(|n| *n != asked.count) {
            refused(Request { count, ..asked });
        }
    }
    for entry in [ENTRIES as u64, 1 << 32, 1 << 53, u64::MAX] {
        refused(request(who, READ, &[entry, 0]));
        refused(request(who, BOUNDS, &[entry]));
    }
    // A severity there is not, a text too long, and what means nothing.
    for bad in [
        0,
        5,
        255,
        3 | 225 << 8,
        3 | 255 << 8,
        3 | 1 << 16,
        3 | 1 << 31,
    ] {
        for words in 2..=ASKED {
            let mut said = vec![0; words];
            said[0] = bad;
            refused(request(who, SAY, &said));
        }
    }
}

#[test]
fn nothing_behind_the_end_of_a_text_is_kept() {
    let mut log = log(1);
    for length in 0..=MOST_TEXT {
        let mut said = vec![u64::MAX; 2 + length.div_ceil(8)];
        said[0] = about(length, 0).raw();
        log.handle(&request(badge(1, 0, 0), SAY, &said), 1);
        let from = bounds(&mut log, 0)[1] - 1;
        let told = read(&mut log, 0, from).unwrap();
        let ones: u32 = told[5..].iter().map(|w| w.count_ones()).sum();
        assert_eq!(ones as usize, length * 8);
    }
}

#[test]
fn a_word_about_a_line_is_whole_or_nothing() {
    for severity in Severity::ALL {
        for (length, lost) in [(0, 0), (1, 1), (224, u32::MAX)] {
            let about = About {
                severity,
                length,
                lost,
            };
            assert_eq!(About::from_raw(about.raw()), Some(about));
        }
    }
    let mut dice = Dice(99);
    for _ in 0..10_000 {
        let raw = dice.throw(u64::MAX) >> dice.throw(64);
        assert!(About::from_raw(raw).is_none_or(|about| about.raw() == raw));
    }
}

// ---- the client -----------------------------------------------------------

/// The log at the other end of every call, unless it is away.
struct Machine {
    log: RefCell<Log<'static>>,
    buffer: [AtomicU64; BUFFER_WORDS],
    badge: Cell<InstanceBadge>,
    now: Cell<u64>,
    away: Cell<Option<Status>>,
    calls: Cell<u32>,
}

const PATIENCE: u64 = 20;

impl Machine {
    fn new() -> Machine {
        Machine {
            log: RefCell::new(log(1)),
            buffer: [const { AtomicU64::new(0) }; BUFFER_WORDS],
            badge: Cell::new(badge(1, 6, MAY_READ)),
            now: Cell::new(1_000),
            away: Cell::new(None),
            calls: Cell::new(0),
        }
    }

    fn kernel(&self) -> Kernel<'_, Machine> {
        Kernel::new(self).with(Buffer::over(&self.buffer))
    }

    fn say(&self, says: &mut Says, code: u64, text: &str) {
        let now = || self.now.get();
        says.say(&self.kernel(), now, (Severity::Warning, code), text);
    }

    fn all(&self, entry: u64) -> Vec<(u64, u64, u32, String)> {
        let (mut from, mut all) = (0, Vec::new());
        let reads = Reads(service());
        while let Some((n, line)) = reads.read(&self.kernel(), (entry, from), 9_999).unwrap() {
            all.push((n & 0xffff, line.code, line.about.lost, line.to_string()));
            from = n + 1;
        }
        all
    }
}

fn service() -> Service {
    Service {
        way: Cap::at(SlotAddr::root(3)),
        patience: PATIENCE,
    }
}

impl Gate for Machine {
    fn enter(&self, r: &mut Registers) {
        self.calls.set(self.calls.get() + 1);
        assert!(r.timeout > self.now.get(), "no deadline to come");
        if let Some(status) = self.away.get() {
            self.now.set(self.now.get() + PATIENCE);
            r.trap = u64::from(status.raw());
            return;
        }
        let info = MessageInfo::from_raw(r.info).unwrap();
        let came = Incoming {
            badge: self.badge.get().raw(),
            label: info.label(),
            words: info.words(),
            caps: info.caps(),
            first: r.words,
        };
        let request = Request::of(&self.kernel(), &came);
        let answer = self.log.borrow_mut().handle(&request, self.now.get());
        let words = answer.words();
        r.trap = 0;
        r.capability = 0;
        r.info = MessageInfo::new(answer.label, words.len() as u8, 0)
            .unwrap()
            .raw();
        for (n, word) in words.iter().enumerate() {
            match n.checked_sub(6) {
                None => r.words[n] = *word,
                Some(n) => self.buffer[n].store(*word, Ordering::Relaxed),
            }
        }
    }
}

#[test]
fn a_line_is_read_as_it_was_said() {
    let m = Machine::new();
    let mut says = Says::new(Some(service()), None);
    let mut texts: Vec<String> = [0, 1, 8, 24, 32, 33, 40, 223, 224]
        .iter()
        .map(|n| "abcdefg".chars().cycle().take(*n).collect())
        .collect();
    // What does not fit is cut between two letters.
    texts.push("x".repeat(300));
    texts.push("a".to_string() + &"é".repeat(120));
    for (n, text) in texts.iter().enumerate() {
        m.say(&mut says, n as u64, text);
    }
    texts[9].truncate(224);
    texts[10].truncate(223);
    let is: Vec<_> = (0..).zip(texts).map(|(n, t)| (n, n, 0, t)).collect();
    assert_eq!(m.all(6), is);
    let bounds = Reads(service()).bounds(&m.kernel(), 6, 9_999).unwrap();
    assert_eq!(
        (bounds.next - bounds.oldest, bounds.pushed, bounds.lost),
        (11, 0, 0)
    );
    // Without the right.
    m.badge.set(badge(1, 6, 0));
    let reads = Reads(service());
    assert_eq!(reads.read(&m.kernel(), (6, 0), 9_999), Err(No::Refused));
    assert_eq!(reads.bounds(&m.kernel(), 6, 9_999), Err(No::Refused));
}

#[test]
fn a_log_that_is_away_costs_little_and_is_told_of() {
    let m = Machine::new();
    let mut says = Says::new(Some(service()), None);
    m.say(&mut says, 0, "here");
    m.away.set(Some(Status::TimedOut));
    let (from, calls) = (m.now.get(), m.calls.get());
    // A thousand lines in two seconds and a half: a try in each second.
    for n in 1..=1000 {
        m.say(&mut says, n, "lost");
        m.now.set(m.now.get() + 2);
    }
    assert!(m.calls.get() - calls <= 3, "{}", m.calls.get() - calls);
    assert!(m.now.get() - from <= 2_000 + 3 * PATIENCE);
    // It is there again, and hears of it with the first that is tried.
    m.away.set(None);
    m.now.set(m.now.get() + 50 * PATIENCE);
    m.say(&mut says, 7, "again");
    m.say(&mut says, 8, "on");
    let told: Vec<_> = m.all(6).into_iter().map(|l| (l.1, l.2)).collect();
    assert_eq!(told, [(0, 0), (7, 1000), (8, 0)]);
    let bounds = Reads(service()).bounds(&m.kernel(), 6, 9_999).unwrap();
    assert_eq!(bounds.lost, 1000);
    // Who has no log says nothing, and calls nobody.
    let calls = m.calls.get();
    m.say(&mut Says::new(None, None), 1, "nobody");
    assert_eq!(m.calls.get(), calls);
}

#[test]
fn a_text_does_not_steer_who_shows_it() {
    let m = Machine::new();
    let mut says = Says::new(Some(service()), None);
    for text in [
        "Grüße, 世界",
        "\u{1b}[2J\r\n",
        "a\\u{1b}",
        "\u{202e}txt\u{200b}\u{feff}",
        "\u{9b}31m\u{7f}",
    ] {
        m.say(&mut says, 0, text);
    }
    // And bytes that are no text.
    let who = badge(1, 6, 0);
    let said = [about(3, 0).raw(), 0, 0x41_ff_1b];
    m.log.borrow_mut().handle(&request(who, SAY, &said), 0);
    let shown: Vec<_> = m.all(6).into_iter().map(|l| l.3).collect();
    let is = [
        "Grüße, 世界",
        "\\u{1b}[2J\\u{d}\\u{a}",
        "a\\u{5c}u{1b}",
        "\\u{202e}txt\\u{200b}\\u{feff}",
        "\\u{9b}31m\\u{7f}",
        "\\u{1b}\\xffA",
    ];
    assert_eq!(shown, is);
}

/// What a server takes with a message stands in its buffer, where the
/// call to the log says that it takes nothing.
#[test]
fn a_server_that_says_a_line_takes_what_it_took() {
    let m = Machine::new();
    let places = Places {
        trap_page: 0x4000,
        buffer: 0x6000,
        stack: 0x8000,
        stack_end: 0xc000,
    };
    let takes = columen_abi::Taking::new(1, true, false, 0).unwrap();
    let given = [(Given::Serves, 5, takes.raw()), (Given::Free, 8, 12)];
    let bytes = write(&places, &given).unwrap();
    let words: Vec<u64> = bytes
        .as_chunks()
        .0
        .iter()
        .copied()
        .map(u64::from_le_bytes)
        .collect();
    let record = Record::read(&words).unwrap();
    let mut slots: Slots<1> = Slots::of_record(&record).unwrap();
    let serving = Serving::of_record(&record, &mut slots).unwrap();
    serving.say(Buffer::over(&m.buffer)).unwrap();
    let taken = |m: &Machine| -> Vec<u64> {
        let all = m.buffer.iter().map(|w| w.load(Ordering::Relaxed));
        all.skip(usize::from(columen_abi::buffer::TAKEN)).collect()
    };
    let before = taken(&m);
    assert!(before.contains(&takes.raw()));
    let mut says = Says::new(Some(service()), Some(serving));
    m.say(&mut says, 0, "a line");
    assert_eq!(taken(&m), before);
    m.away.set(Some(Status::PeerGone));
    m.say(&mut says, 0, "a line that is lost");
    assert_eq!(taken(&m), before);
}

/// A log that says no is one that has not kept the line.
#[test]
fn a_line_that_is_refused_is_lost() {
    let m = Machine::new();
    let mut says = Says::new(Some(service()), None);
    m.badge.set(badge(0, 6, 0));
    m.say(&mut says, 1, "of no instance");
    m.badge.set(badge(1, 6, MAY_READ));
    m.now.set(m.now.get() + 50 * PATIENCE);
    m.say(&mut says, 2, "of one");
    let told: Vec<_> = m.all(6).into_iter().map(|l| (l.1, l.2)).collect();
    assert_eq!(told, [(2, 1)]);
}

/// Who calls is known by its badge, and that is never taken for a
/// number: it is looked at here once, where the message comes in.
#[test]
fn a_badge_is_taken_apart_in_one_place() {
    let sources = [
        include_str!("lib.rs"),
        include_str!("rings.rs"),
        include_str!("client.rs"),
        include_str!("main.rs"),
    ];
    let count = |what: &str| -> usize { sources.iter().map(|s| s.matches(what).count()).sum() };
    assert_eq!((count("m.badge"), count(".badge")), (1, 1));
    assert_eq!(count(".raw()") - count("about.raw()"), 0);
}

#[test]
fn a_line_is_owed_until_it_arrives() {
    use crate::owes::{Owes, NO_ROOM};
    let mut owes: Owes<2> = Owes::new();
    assert_eq!(owes.next(), None);
    let line = |code, text| ((Severity::Note, code), text);
    for (code, text) in [(1, "a"), (2, "b"), (3, "a"), (4, "c")] {
        owes.owes(line(code, text));
    }
    assert_eq!(owes.next(), Some(0));
    // The log takes none, and then one, and then both.
    for (now, takes, tried) in [
        (10, 0, vec![line(3, "a")]),
        (109, 9, vec![]),
        (110, 1, vec![line(3, "a"), line(2, "b")]),
        // And that there was one more.
        (
            210,
            9,
            vec![line(2, "b"), ((Severity::Warning, 1), NO_ROOM)],
        ),
        (211, 9, vec![]),
    ] {
        let mut all = vec![];
        owes.says(now, 100, |line| {
            all.push(*line);
            all.len() <= takes
        });
        assert_eq!(all, tried, "{now}");
        let next = [(10, Some(110)), (109, Some(110)), (110, Some(210))];
        let next = next.iter().find(|(at, _)| *at == now);
        assert_eq!(owes.next(), next.and_then(|(_, next)| *next));
    }
    owes.owes(line(5, "c"));
    assert_eq!(owes.next(), Some(210));
    // Nothing but that, which is owed until it arrives like all others.
    let mut owes: Owes<0> = Owes::new();
    owes.owes(line(1, "a"));
    owes.owes(line(1, "a"));
    for (now, takes) in [(1, false), (200, true)] {
        let mut all = vec![];
        owes.says(now, 100, |line| {
            all.push(*line);
            takes
        });
        assert_eq!(all, [((Severity::Warning, 2), NO_ROOM)]);
        assert_eq!(owes.next().is_none(), takes);
    }
}
