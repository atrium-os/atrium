//! Questions, and what may come back.

#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]

extern crate std;

use crate::message::{Came, Kind, Less, Question, Says, MOST_ADDRESSES, MOST_QUESTION};
use crate::name::Name;
use columen_filter::address::Address;
use std::vec;
use std::vec::Vec;

/// Numbers that look like chance, and the same ones each time.
struct Chance(u64);

impl Chance {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ z >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ z >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ z >> 31
    }

    fn below(&mut self, end: u64) -> u64 {
        self.next() % end
    }

    fn one_in(&mut self, many: u64) -> bool {
        self.below(many) == 0
    }
}

const ASKED: &str = "www.example.com";

fn question(name: &str) -> Question {
    Question {
        number: 0x1234,
        name: Name::of(name.as_bytes()).unwrap(),
        kind: Kind::Four,
        large: [0; 4],
        ours: *b"ourwords",
        theirs: None,
        knows_cookies: false,
    }
}

fn written(question: &Question) -> Vec<u8> {
    let mut to = [0; MOST_QUESTION];
    let length = question.write(&mut to).unwrap();
    to[..length].to_vec()
}

/// A message as a server would write it. Its names are written out, or go on
/// where the same was written before.
struct Message {
    bytes: Vec<u8>,
    places: Vec<(Vec<u8>, usize)>,
    /// Whether names go on elsewhere.
    jumps: bool,
}

impl Message {
    /// The answer to this question, with this in its flags.
    fn to(question: &Question, flags: u16) -> Message {
        let asked = written(question);
        let end = 12 + question.name.bytes().len() + 4;
        let mut bytes = asked[..end].to_vec();
        bytes[2..4].copy_from_slice(&(0x8180 | flags).to_be_bytes());
        bytes[6..12].fill(0);
        let mut message = Message {
            bytes,
            places: vec![],
            jumps: true,
        };
        message.knows(question.name.bytes(), 12);
        message
    }

    /// A name stands here, and with it the end of each of its parts.
    fn knows(&mut self, name: &[u8], at: usize) {
        let mut start = 0;
        while name[start] != 0 {
            self.places.push((name[start..].to_vec(), at + start));
            start += 1 + usize::from(name[start]);
        }
    }

    fn name(&mut self, name: &[u8]) {
        let (at, mut rest) = (self.bytes.len(), name);
        while rest[0] != 0 {
            let place = self.places.iter().find(|(is, _)| *is == rest);
            if let Some((_, place)) = place.filter(|_| self.jumps) {
                let jump = 0xc000 | *place as u16;
                self.bytes.extend(jump.to_be_bytes());
                return;
            }
            let (part, more) = rest.split_at(1 + usize::from(rest[0]));
            self.bytes.extend(part);
            rest = more;
        }
        self.bytes.push(0);
        self.knows(name, at);
    }

    /// In `part` 0, 1 or 2; its data is written by `data`.
    fn record(
        &mut self,
        part: usize,
        (name, kind, seconds): (&str, u16, u32),
        data: impl FnOnce(&mut Message),
    ) {
        let at = 6 + 2 * part;
        let count = u16::from_be_bytes(self.bytes[at..at + 2].try_into().unwrap());
        self.bytes[at..at + 2].copy_from_slice(&(count + 1).to_be_bytes());
        self.name(&wire(name));
        self.bytes.extend(kind.to_be_bytes());
        self.bytes.extend([0, 1]);
        self.bytes.extend(seconds.to_be_bytes());
        let length = self.bytes.len();
        self.bytes.extend([0, 0]);
        data(self);
        let long = (self.bytes.len() - length - 2) as u16;
        self.bytes[length..length + 2].copy_from_slice(&long.to_be_bytes());
    }

    fn address(&mut self, name: &str, seconds: u32, is: [u8; 4]) {
        self.record(0, (name, 1, seconds), |m| m.bytes.extend(is));
    }

    fn other(&mut self, name: &str, seconds: u32, is: &str) {
        self.record(0, (name, 5, seconds), |m| m.name(&wire(is)));
    }

    fn start(&mut self, area: &str, seconds: u32, least: u32) {
        self.record(1, (area, 6, seconds), |m| {
            m.name(&wire("ns.example.com"));
            m.name(&wire("somebody.example.com"));
            for number in [7, 1, 2, 3, least] {
                m.bytes.extend(number.to_be_bytes());
            }
        });
    }

    /// What the server says of itself, with the high part of how it went.
    fn options(&mut self, high: u8, options: &[(u16, &[u8])]) {
        let seconds = u32::from(high) << 24;
        self.record(2, ("", 41, seconds), |m| {
            for (which, what) in options {
                m.bytes.extend(which.to_be_bytes());
                m.bytes.extend((what.len() as u16).to_be_bytes());
                m.bytes.extend(*what);
            }
        });
    }
}

/// Any name, as it is in a message: also one that an app may not ask for.
fn wire(name: &str) -> Vec<u8> {
    let mut all = vec![];
    for part in name.split('.').filter(|part| !part.is_empty()) {
        all.push(part.len() as u8);
        all.extend(part.as_bytes());
    }
    all.push(0);
    all
}

fn says(question: &Question, message: &Message) -> Says {
    match question.read(&message.bytes) {
        Came::Is(answer) => answer.says,
        came => panic!("{came:?}"),
    }
}

fn addresses(says: Says) -> (Vec<[u8; 4]>, u32) {
    let Says::Addresses(found) = says else {
        panic!("{says:?}");
    };
    let all = found.all().iter().map(|a| a.as_four().unwrap());
    (all.collect(), found.seconds)
}

#[test]
fn a_question_is_as_the_rfcs_have_it() {
    let mut question = question("a.bc");
    let plain = b"\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x01\
        \x01a\x02bc\x00\x00\x01\x00\x01\
        \x00\x00\x29\x04\xd0\x00\x00\x00\x00\x00\x0c\x00\x0a\x00\x08ourwords";
    assert_eq!(written(&question), plain);
    // The letters are bytes 1, 3 and 4 of the name.
    (question.kind, question.large) = (Kind::Six, [0b1_0110, 0, 0, 0]);
    let is = written(&question);
    assert_eq!(is[12..22], *b"\x01A\x02bC\x00\x00\x1c\x00\x01");

    // What the server gave goes back to it.
    let mut message = Message::to(&question, 0);
    message.options(0, &[(10, b"ourwordsand theirs")]);
    let Came::Is(answer) = question.read(&message.bytes) else {
        panic!();
    };
    question.theirs = answer.theirs;
    let is = written(&question);
    assert_eq!(
        is[is.len() - 24..],
        *b"\x00\x16\x00\x0a\x00\x12ourwordsand theirs"
    );

    // The longest that there is has room.
    let most = [&"a".repeat(63)[..]; 3].join(".");
    question.name = Name::of(std::format!("{most}.{}", "b".repeat(61)).as_bytes()).unwrap();
    assert_eq!(question.name.bytes().len(), 255);
    let mut message = Message::to(&question, 0);
    message.options(0, &[(10, &[&question.ours[..], &[7; 32]].concat())]);
    let Came::Is(answer) = question.read(&message.bytes) else {
        panic!();
    };
    question.theirs = answer.theirs;
    assert_eq!(written(&question).len(), MOST_QUESTION);
}

#[test]
fn a_name_has_its_addresses() {
    let question = question(ASKED);
    let mut m = Message::to(&question, 0);
    m.address(ASKED, 300, [9, 8, 7, 6]);
    m.address("other.example.com", 1, [1, 1, 1, 1]);
    m.address(ASKED, 200, [9, 8, 7, 5]);
    assert_eq!(
        addresses(says(&question, &m)),
        (vec![[9, 8, 7, 6], [9, 8, 7, 5]], 200)
    );

    // By other names, in any order, and no longer than the shortest.
    for jumps in [false, true] {
        let mut m = Message::to(&question, 0);
        m.jumps = jumps;
        m.address("c.net", 90, [5, 5, 5, 5]);
        m.address(ASKED, 1, [6, 6, 6, 6]);
        m.other("b.org", 50, "C.net");
        m.other(ASKED, 70, "B.org");
        m.address("b.org", 2, [7, 7, 7, 7]);
        assert_eq!(addresses(says(&question, &m)), (vec![[5, 5, 5, 5]], 50));
    }

    // So many, and no more.
    let mut m = Message::to(&question, 0);
    for n in 1..=9 {
        m.address(ASKED, 100 - u32::from(n), [9, 9, 9, n]);
    }
    let (all, seconds) = addresses(says(&question, &m));
    assert_eq!(
        (all.len(), all[7], seconds),
        (MOST_ADDRESSES, [9, 9, 9, 8], 92)
    );

    // A time that is none.
    let mut m = Message::to(&question, 0);
    m.address(ASKED, 1 << 31, [9, 9, 9, 9]);
    assert_eq!(addresses(says(&question, &m)).1, 0);
}

#[test]
fn a_name_has_addresses_of_the_other_kind() {
    let mut question = question(ASKED);
    question.kind = Kind::Six;
    let mut m = Message::to(&question, 0);
    let good = [0x26, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9];
    let four = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 9, 8, 7, 6];
    for is in [four, good] {
        m.record(0, (ASKED, 28, 60), |m| m.bytes.extend(is));
    }
    m.address(ASKED, 60, [9, 8, 7, 6]);
    let Says::Addresses(found) = says(&question, &m) else {
        panic!();
    };
    assert_eq!(found.all(), [Address::six(good)]);
}

/// An address counts among the answers alone, and where an area begins not
/// there; and both only for the Internet.
#[test]
fn each_has_its_place() {
    let question = question(ASKED);
    for part in 0..3 {
        for class in [1, 3] {
            let mut m = Message::to(&question, 0);
            m.record(part, (ASKED, 1, 60), |m| m.bytes.extend([9, 8, 7, 6]));
            let end = m.bytes.len();
            m.bytes[end - 11] = class;
            let found = matches!(says(&question, &m), Says::Addresses(_));
            assert_eq!(found, part == 0 && class == 1, "{part} {class}");
            let mut m = Message::to(&question, 0);
            m.jumps = false;
            m.record(part, (ASKED, 6, 60), |m| m.bytes.extend([0; 22]));
            let end = m.bytes.len();
            (m.bytes[end - 29], m.bytes[end - 1]) = (class, 40);
            let seconds = if part == 1 && class == 1 { 40 } else { 0 };
            assert_eq!(says(&question, &m), Says::Nothing(seconds), "{part}");
        }
    }
}

#[test]
fn nothing_is_an_answer_too() {
    let question = question(ASKED);
    for flags in [0, 3] {
        let mut m = Message::to(&question, flags);
        assert_eq!(says(&question, &m), Says::Nothing(0));
        m.start("example.com", 500, 40);
        assert_eq!(says(&question, &m), Says::Nothing(40));
        // Said by who has no say in it.
        let mut m = Message::to(&question, flags);
        m.start("example.org", 500, 40);
        assert_eq!(says(&question, &m), Says::Nothing(0));
        // Of the name that it is another for.
        let mut m = Message::to(&question, flags);
        m.other(ASKED, 30, "x.example.org");
        m.start("example.org", 35, 40);
        assert_eq!(says(&question, &m), Says::Nothing(30));
    }
    // There is no such name, and here is its address.
    let mut m = Message::to(&question, 3);
    m.address(ASKED, 60, [9, 9, 9, 9]);
    assert_eq!(says(&question, &m), Says::Nothing(0));
    // Where nobody can be.
    let mut m = Message::to(&question, 0);
    for no in [[0, 0, 0, 0], [127, 0, 0, 1], [224, 0, 0, 1], [255; 4]] {
        m.address(ASKED, 60, no);
    }
    assert_eq!(says(&question, &m), Says::Nothing(0));
    m.address(ASKED, 60, [10, 0, 0, 1]);
    assert_eq!(addresses(says(&question, &m)), (vec![[10, 0, 0, 1]], 60));
}

#[test]
fn a_server_that_can_not_help() {
    let question = question(ASKED);
    for flags in [1, 2, 4, 5, 9, 15] {
        let m = Message::to(&question, flags);
        assert_eq!(says(&question, &m), Says::No, "{flags}");
    }
    let mut m = Message::to(&question, 0);
    m.options(1, &[]);
    assert_eq!(says(&question, &m), Says::No);

    // It was cut, wherever that is.
    let mut m = Message::to(&question, 0x0200);
    m.address(ASKED, 60, [9, 9, 9, 9]);
    assert_eq!(says(&question, &m), Says::Cut);
    for _ in 0..16 {
        m.bytes.pop();
        assert_eq!(says(&question, &m), Says::Cut);
    }

    // Other names in a circle, and more of them than we follow.
    let mut m = Message::to(&question, 0);
    m.other(ASKED, 60, "a.b");
    m.other("a.b", 60, ASKED);
    assert_eq!(says(&question, &m), Says::No);
    for many in [8, 9] {
        let mut m = Message::to(&question, 0);
        let mut last = std::string::String::from(ASKED);
        for n in 0..many {
            let next = std::format!("n{n}.b");
            m.other(&last, 60, &next);
            last = next;
        }
        m.address(&last, 60, [9, 9, 9, 9]);
        let is = says(&question, &m);
        assert_eq!(is == Says::No, many == 9, "{is:?}");
    }
}

#[test]
fn a_cookie_comes_back() {
    let mut question = question(ASKED);
    let with = |cookie: &[u8]| {
        let mut m = Message::to(&question, 0);
        m.address(ASKED, 60, [9, 9, 9, 9]);
        m.options(0, &[(3, b"somewhere"), (10, cookie)]);
        m.bytes
    };
    let whole = with(b"ourwordstheirs--");
    let others = with(b"ourwordstheirs-");
    let strange = with(b"Ourwordstheirs--");
    let long = with(&[&b"ourwords"[..], &[7; 33]].concat());
    let Came::Is(answer) = question.read(&whole) else {
        panic!();
    };
    assert_eq!(answer.theirs.unwrap().bytes(), b"theirs--");
    let mut none = Message::to(&question, 0);
    none.address(ASKED, 60, [9, 9, 9, 9]);
    let mut again = Message::to(&question, 7);
    again.options(1, &[(10, b"ourwordstheirs--")]);
    for knows in [false, true] {
        question.knows_cookies = knows;
        assert_eq!(question.read(&others), Came::Strange);
        assert_eq!(question.read(&strange), Came::Strange);
        // Who knew them before doesn't forget them, as a rule.
        let less = Less {
            letters: false,
            cookie: true,
        };
        let came = question.read(&none.bytes);
        assert_eq!(matches!(came, Came::Less(is, _) if is == less), knows);
        assert_eq!(says(&question, &again), Says::Again);
        // Without one it is a server that can't help.
        let mut none = Message::to(&question, 7);
        none.options(1, &[]);
        if !knows {
            assert_eq!(says(&question, &none), Says::No);
        }
    }
    assert_eq!(question.read(&long), Came::Strange);
}

#[test]
fn what_is_not_to_the_question_is_strange() {
    let mut question = question(ASKED);
    question.large = [0b1010_1010_1010_1010, 0, 0, 0];
    let mut m = Message::to(&question, 0);
    m.address(ASKED, 60, [9, 8, 7, 6]);
    let good = question.read(&m.bytes);
    assert!(matches!(good, Came::Is(_)));
    let end = 12 + question.name.bytes().len() + 4;
    for bit in 0..end * 8 {
        let mut bytes = m.bytes.clone();
        bytes[bit / 8] ^= 1 << (bit % 8);
        let came = question.read(&bytes);
        // Whoever asks on, or knows it by itself, and what nobody uses yet.
        let same = matches!(bit, 16 | 18 | 28..=31);
        let letter = bit / 8 >= 12 && bit % 8 == 5 && m.bytes[bit / 8].is_ascii_alphabetic();
        match came {
            Came::Strange => assert!(!same && !letter, "{bit}"),
            Came::Less(less, is) => {
                assert!(letter && !less.cookie && Came::Is(is) == good, "{bit}")
            }
            // Another number of how it went, or it was cut.
            Came::Is(_) if matches!(bit, 17 | 24..=27) => assert_ne!(came, good, "{bit}"),
            Came::Is(_) => assert!(same && came == good, "{bit}"),
        }
    }
    // More than it says.
    let more = [&m.bytes[..], &[0]].concat();
    assert_eq!(question.read(&more), Came::Strange);
    // Any part of it.
    for end in 0..m.bytes.len() {
        assert_eq!(question.read(&m.bytes[..end]), Came::Strange, "{end}");
    }
    // The question itself, and all letters small.
    assert_eq!(question.read(&written(&question)), Came::Strange);
    let small = Question {
        large: [0; 4],
        ..question
    };
    let m = Message::to(&small, 0);
    assert!(matches!(question.read(&m.bytes), Came::Less(..)));
}

#[test]
fn names_that_go_on_in_a_circle_end() {
    let question = question(ASKED);
    let m = Message::to(&question, 0);
    let end = m.bytes.len();
    let record = |name: &[u8]| {
        let mut bytes = m.bytes.clone();
        bytes[7] = 1;
        bytes.extend(name);
        bytes.extend([0, 1, 0, 1, 0, 0, 0, 9, 0, 4, 9, 9, 9, 9]);
        question.read(&bytes)
    };
    let to = |at: usize| (0xc000 | at as u16).to_be_bytes();
    assert!(matches!(record(&to(12)), Came::Is(_)));
    // To itself, to the next byte, beyond the end, and to what goes on here.
    for at in [end, end + 1, 0x3fff] {
        assert_eq!(record(&to(at)), Came::Strange, "{at}");
    }
    let there_and_back = [&[1, b'a'][..], &to(end)].concat();
    assert_eq!(record(&there_and_back), Came::Strange);
    for kind in [0x40, 0x80] {
        assert_eq!(record(&[kind, 0]), Came::Strange);
    }
    // To a name that stands further on, which is whole and the right one.
    let whole = wire(ASKED);
    let rest = [0, 1, 0, 1, 0, 0, 0, 9, 0, 4, 9, 9, 9, 9];
    let second = end + 2 + rest.len();
    for (name, good) in [(to(12), true), (to(second), false)] {
        let mut bytes = m.bytes.clone();
        bytes[7] = 2;
        for part in [&name[..], &rest, &whole, &rest] {
            bytes.extend(part);
        }
        assert_eq!(matches!(question.read(&bytes), Came::Is(_)), good);
    }
    // One that gets too long by going on.
    let mut long = vec![63; 1];
    long.extend([b'a'; 63]);
    let long = long.repeat(3);
    let fits = [&long[..], &[1, b'a'], &[43], &[b'b'; 43], &to(12)].concat();
    assert!(matches!(record(&fits), Came::Is(_)));
    let not = [&long[..], &[2, b'a', b'a'], &[43], &[b'b'; 43], &to(12)].concat();
    assert_eq!(record(&not), Came::Strange);
}

#[test]
fn there_is_one_record_of_options_and_it_has_no_name() {
    let question = question(ASKED);
    let m = Message::to(&question, 0);
    let options = [0, 41, 4, 208, 0, 0, 0, 0, 0, 0];
    let read = |names: &[&[u8]]| {
        let mut bytes = m.bytes.clone();
        bytes[11] = names.len() as u8;
        for name in names {
            bytes.extend(*name);
            bytes.extend(options);
        }
        question.read(&bytes) != Came::Strange
    };
    assert!(read(&[]) && read(&[&[0]]));
    assert!(!read(&[&[0], &[0]]));
    assert!(!read(&[&[1, b'a', 0]]) && !read(&[&[0xc0, 12]]));
}

/// Of a random message with other names, others' addresses and garbage, what
/// is told is what the plainest account of it says.
#[test]
fn what_is_told_is_what_was_said() {
    let mut chance = Chance(7);
    let names = [ASKED, "a.b", "b.b", "c.www.example.com", "example.com"];
    let (mut told, mut followed) = (0, 0);
    for round in 0..20_000 {
        let mut question = question(ASKED);
        question.large = [chance.next(); 4];
        let mut m = Message::to(&question, 0);
        m.jumps = chance.one_in(2);
        let mut others: Vec<(&str, u32, &str)> = vec![];
        let mut addresses = vec![];
        for _ in 0..chance.below(9) {
            let name = names[chance.below(5) as usize];
            let seconds = chance.below(1000) as u32;
            match chance.below(4) {
                0 => {
                    let is = names[chance.below(5) as usize];
                    m.other(name, seconds, is);
                    others.push((name, seconds, is));
                }
                1 => m.record(0, (name, 16, seconds), |m| m.bytes.extend([3, 1, 5, 0])),
                _ => {
                    let is = [9, 9, 9, chance.below(200) as u8];
                    m.address(name, seconds, is);
                    addresses.push((name, seconds, is));
                }
            }
        }
        if chance.one_in(2) {
            m.options(0, &[(12, &[0; 5])]);
        }
        let (mut name, mut least, mut steps) = (ASKED, u32::MAX, 0);
        while let Some((_, seconds, is)) = others.iter().find(|other| other.0 == name) {
            (name, least, steps) = (is, least.min(*seconds), steps + 1);
            if steps > 8 {
                break;
            }
        }
        let its: Vec<_> = addresses.iter().filter(|a| a.0 == name).collect();
        let is = says(&question, &m);
        if steps > 8 {
            assert_eq!(is, Says::No, "{round}");
        } else if its.is_empty() {
            assert!(matches!(is, Says::Nothing(0)), "{round}");
        } else {
            let seconds = its.iter().map(|a| a.1).chain([least]).min().unwrap();
            let all = its.iter().map(|a| a.2).collect();
            assert_eq!(
                super::tests_message::addresses(is),
                (all, seconds),
                "{round}"
            );
            told += 1;
            followed += usize::from(steps > 0);
        }
        // And nothing in it that is wrong can do harm.
        for _ in 0..3 {
            let mut bytes = m.bytes.clone();
            for _ in 0..=chance.below(4) {
                let at = chance.below(bytes.len() as u64) as usize;
                bytes[at] = chance.next() as u8;
            }
            bytes.truncate(chance.below(bytes.len() as u64 * 4) as usize + 1);
            let _ = question.read(&bytes);
        }
    }
    assert!(told > 5000 && followed > 800, "{told} {followed}");
}

/// As another program writes and reads them: `scripts/columen-names-vectors.py`
/// made these, and can make more, which `NAMES_VECTORS` then names.
#[test]
fn others_have_it_the_same_way() {
    let bytes = |hex: &str| -> Vec<u8> {
        let all = (0..hex.len()).step_by(2);
        all.map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
            .collect()
    };
    let more = std::env::var("NAMES_VECTORS").map(|path| std::fs::read_to_string(path).unwrap());
    let all = more.unwrap_or_else(|_| include_str!("vectors.txt").into());
    let mut count = [0; 2];
    for line in all.lines() {
        let parts: Vec<&str> = line.split(' ').collect();
        let [kind, cased, asked, answer, what, seconds] = parts[..] else {
            panic!("{line}");
        };
        let (asked, answer) = (bytes(asked), bytes(answer));
        let mut question = question(cased);
        question.number = u16::from_be_bytes([asked[0], asked[1]]);
        if kind == "AAAA" {
            question.kind = Kind::Six;
        }
        // The name has a byte before it that the text hasn't.
        for (at, letter) in (1..).zip(cased.bytes()) {
            question.large[at / 64] |= u64::from(letter.is_ascii_uppercase()) << (at % 64);
        }
        assert_eq!(written(&question), asked, "{line}");
        let Came::Is(is) = question.read(&answer) else {
            panic!("{line}");
        };
        let least = seconds.parse().unwrap_or(0);
        count[usize::from(what == "N")] += 1;
        if what == "N" {
            assert_eq!(is.says, Says::Nothing(least), "{line}");
            continue;
        }
        let Says::Addresses(found) = is.says else {
            panic!("{line}");
        };
        let all = what.split(',').map(|text| match text.parse().unwrap() {
            std::net::IpAddr::V4(four) => Address::four(four.octets()),
            std::net::IpAddr::V6(six) => Address::six(six.octets()),
        });
        let all: Vec<Address> = all.collect();
        assert_eq!((found.all(), found.seconds), (&all[..], least), "{line}");
    }
    assert!(count.iter().all(|many| *many > 10), "{count:?}");
}
