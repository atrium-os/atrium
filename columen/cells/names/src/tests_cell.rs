//! The cell without a kernel: its calls, and a network with servers that are
//! slow, silent or wrong, and somebody who guesses.

#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]

extern crate std;

use crate::calls::{
    look, looked, Heard, ANOTHER, AROUND, ASK_ROOM, DONE, FULL, HEAR, INTERNET, LOOK, MOST_TEXT,
    REFUSED,
};
use crate::known::{Known, MOST_KNOWN};
use crate::message::LONGEST;
use crate::message::{Addresses, Kind};
use crate::name::Name;
use crate::post::{Broken, Post, Slots};
use crate::questions::{Questions, Sockets, Told, MOST_OPEN};
use crate::service::{Answer, Names, Request};
use crate::MOST_APPS;
use columen_filter::address::Address;
use columen_net::Give;
use columen_rt::badge::InstanceBadge;
use columen_rt::ipc::HandedOver;
use columen_rt::secret::Secret;
use columen_stack::calls::About;
use columen_stack::datagrams::{Head, HEAD};
use columen_stack::work::{Done, MOST_APP_SLOTS};
use std::boxed::Box;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::vec;
use std::vec::Vec;

const HZ: u64 = 1000;
const EPOCH: u64 = 77;
const SLOTS: u8 = 16;

fn questions() -> Questions {
    let table = Box::leak(Box::new([[None; MOST_OPEN]; MOST_APPS]));
    Questions::new(table, Secret([5, 6]), 0, HZ)
}

fn about(names: [[u8; 4]; 3]) -> About {
    About {
        changes: 1,
        networks: 1,
        four: Some([192, 168, 7, 20]),
        bits: 24,
        names,
        longest: 1472,
        is_in: true,
    }
}

const SERVER: [u8; 4] = [192, 168, 7, 1];
const OTHER: [u8; 4] = [9, 9, 9, 9];

/// The stack: who has which slot, and what is in them.
struct Stack {
    bytes: Vec<u8>,
    open: BTreeMap<u64, Address>,
    ever: u64,
    empty: VecDeque<u8>,
    /// The slots of what was sent that are not back, and how many it keeps.
    sent: VecDeque<u8>,
    keeps: usize,
}

impl Slots for Stack {
    fn read(&self, slot: u8, into: &mut [u8]) -> Option<()> {
        let at = usize::from(slot) * 2048;
        into.copy_from_slice(self.bytes.get(at..at + into.len())?);
        Some(())
    }

    fn write(&mut self, slot: u8, bytes: &[u8]) -> Option<()> {
        let at = usize::from(slot) * 2048;
        self.bytes
            .get_mut(at..at + bytes.len())?
            .copy_from_slice(bytes);
        Some(())
    }
}

struct Opens<'a>(&'a mut BTreeMap<u64, Address>, &'a mut u64);

impl Sockets for Opens<'_> {
    fn open(&mut self, server: Address) -> Option<u64> {
        // Never as many as the stack allows an app.
        assert!(self.0.len() < 64, "no socket is closed");
        *self.1 += 1;
        self.0.insert(*self.1, server);
        Some(*self.1)
    }

    fn close(&mut self, number: u64) {
        assert!(self.0.remove(&number).is_some());
    }
}

struct Rig {
    names: Names,
    post: Post,
    stack: Stack,
    now: u64,
}

/// What was sent: the socket, and the question.
struct Sent {
    head: Head,
    bytes: Vec<u8>,
}

impl Sent {
    fn question(&self) -> usize {
        let end = self.bytes[12..].iter().position(|b| *b == 0).unwrap();
        12 + end + 1 + 4
    }

    /// The name as it was asked, in small letters, by its first part.
    fn first(&self) -> Vec<u8> {
        let length = usize::from(self.bytes[12]);
        self.bytes[13..13 + length].to_ascii_lowercase()
    }

    fn answer(&self, all: &[[u8; 4]]) -> Vec<u8> {
        let mut m = self.bytes[..self.question()].to_vec();
        (m[2], m[3], m[11]) = (0x81, 0x80, 0);
        m[7] = u8::try_from(all.len()).unwrap();
        for address in all {
            m.extend([0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
            m.extend(address);
        }
        m
    }
}

impl Rig {
    fn new(about: &About) -> Rig {
        let mut names = Names::new(EPOCH, questions());
        names.network(Some(about), 0);
        Rig {
            names,
            post: Post::new(SLOTS).unwrap(),
            stack: Stack {
                bytes: vec![0; 2048 * usize::from(SLOTS)],
                open: BTreeMap::new(),
                ever: 0,
                empty: VecDeque::new(),
                sent: VecDeque::new(),
                keeps: 0,
            },
            now: 0,
        }
    }

    fn ask(&mut self, badge: InstanceBadge, label: u16, words: &[u64]) -> Answer {
        let handled = self.handle(badge, label, words);
        assert_eq!(handled.1, None);
        handled.0
    }

    fn handle(
        &mut self,
        badge: InstanceBadge,
        label: u16,
        words: &[u64],
    ) -> (Answer, Option<usize>) {
        let mut room = [0; ASK_ROOM];
        room[..words.len()].copy_from_slice(words);
        let request = Request {
            badge: badge.raw(),
            label,
            count: words.len(),
        };
        let handled = self.names.handle(request, &room, self.now);
        (handled.answer, handled.ends)
    }

    fn look(&mut self, badge: InstanceBadge, name: &str) -> Answer {
        let (words, count) = look(name.as_bytes(), Kind::Four).unwrap();
        self.ask(badge, LOOK, &words[..count])
    }

    /// The number of the question, which is asked.
    fn number(&mut self, badge: InstanceBadge, name: &str) -> u64 {
        match self.look(badge, name) {
            Answer::Now(DONE, [EPOCH, number], 2) => number,
            other => panic!("{other:?}"),
        }
    }

    /// One exchange: the stack has the slots, and sends what is to be sent.
    fn sends(&mut self) -> Vec<Sent> {
        self.names.questions.is_late(self.now);
        let mut gives = [(0, Give::Fill); MOST_APP_SLOTS];
        let Stack { open, ever, .. } = &mut self.stack;
        // Sockets and memory are two things of the stack.
        let (mut opened, mut count) = (core::mem::take(open), *ever);
        let mut sockets = Opens(&mut opened, &mut count);
        let with = (&mut self.stack, &mut sockets);
        let many = self
            .post
            .gives(&mut self.names.questions, with, self.now, &mut gives);
        (self.stack.open, self.stack.ever) = (opened, count);
        let mut sent = vec![];
        for (slot, give) in &gives[..many.unwrap()] {
            let Give::Send(length) = give else {
                assert!(*slot < SLOTS / 2 && !self.stack.empty.contains(slot));
                self.stack.empty.push_back(*slot);
                continue;
            };
            assert!(*slot >= SLOTS / 2);
            let mut bytes = vec![0; usize::from(*length)];
            self.stack.read(*slot, &mut bytes).unwrap();
            let head = Head::of(bytes.first_chunk().unwrap()).unwrap();
            assert_eq!(self.stack.open[&head.socket], head.other);
            assert_eq!(head.port, 53);
            let servers = [SERVER, OTHER].map(Address::four);
            assert!(servers.contains(&head.other));
            let bytes = bytes[HEAD..].to_vec();
            sent.push(Sent { head, bytes });
            self.stack.sent.push_back(*slot);
        }
        // Some are back a while later.
        while self.stack.sent.len() > self.stack.keeps {
            let slot = self.stack.sent.pop_front().unwrap();
            self.back(slot, Done::Sent).unwrap();
        }
        sent
    }

    fn back(&mut self, slot: u8, how: Done) -> Result<(), Broken> {
        let back = (slot, how);
        let questions = &mut self.names.questions;
        self.post.back(back, questions, &self.stack, self.now)
    }

    /// This comes for the socket of this head, in the next empty slot.
    fn comes(&mut self, head: Head, message: &[u8]) {
        let slot = self.stack.empty.pop_front().unwrap();
        self.stack.write(slot, &head.bytes()).unwrap();
        let at = usize::from(slot) * 2048 + HEAD;
        self.stack.bytes[at..at + message.len()].copy_from_slice(message);
        let length = u16::try_from(HEAD + message.len()).unwrap();
        self.back(slot, Done::Filled(length)).unwrap();
    }

    /// What the next app that waits hears, which it has then.
    fn hears(&mut self) -> Option<(usize, Heard)> {
        let (app, heard) = self.names.answers()?;
        self.names
            .arrived(app, heard.number, Some(HandedOver::Whole));
        Some((app, heard))
    }
}

fn badge(entry: u64, times: u64, rights: u32) -> InstanceBadge {
    let number = (1..1 << 20).filter(|n| InstanceBadge::from_raw(*n).entry() as u64 == entry);
    let number = number.into_iter().nth(times as usize).unwrap();
    InstanceBadge::new(number, rights).unwrap()
}

#[test]
fn a_request_says_what_was_asked() {
    let long = [b'a'; MOST_TEXT + 1];
    for length in [0, 1, 7, 8, 9, 200, MOST_TEXT] {
        for kind in [Kind::Four, Kind::Six] {
            let (words, count) = look(&long[..length], kind).unwrap();
            let mut text = [0; MOST_TEXT + 2];
            assert_eq!(looked(&words[..count], &mut text), Some((length, kind)));
            assert_eq!(text[..length], long[..length]);
            assert_eq!(looked(&words[..count - 1], &mut text), None);
            if let Some(more) = words.get(..=count) {
                assert_eq!(looked(more, &mut text), None);
            }
        }
    }
    assert!(look(&long, Kind::Four).is_none());
    let mut text = [0; MOST_TEXT + 2];
    for words in [[5, 1, 0], [4, 255, 0], [4, u64::MAX, 0], [4, 9, 0]] {
        assert_eq!(looked(&words, &mut text), None);
    }
}

#[test]
fn what_is_heard_is_what_was_said() {
    let some = [Address::four([1, 2, 3, 4]), Address::six([0x20; 16])];
    let many = Addresses::of([some[0]; 8].into_iter(), 9).unwrap();
    assert_eq!(Addresses::of([some[0]; 9].into_iter(), 9), None);
    for told in [
        Told::Addresses(Addresses::of(some.into_iter(), u32::MAX).unwrap()),
        Told::Addresses(many),
        Told::Nothing(17),
        Told::Nobody,
        Told::Strange,
        Told::Longer,
    ] {
        let heard = Heard {
            epoch: 1,
            network: 2,
            number: 3,
            told,
            around: 2,
        };
        let (words, count) = heard.words();
        assert_eq!(Heard::of(&words[..count]), Some(heard));
        assert_eq!(Heard::of(&words[..count - 1]), None);
        if let Told::Addresses(all) = told {
            let all = all.all().iter().enumerate();
            let all = all.map(|(n, address)| (*address, n == 1));
            assert!(heard.addresses().eq(all));
        }
        for (n, wrong) in [(3, 0), (3, 6), (4, 1 << 32), (5, 256)] {
            let mut words = words;
            words[n] = wrong;
            assert_eq!(Heard::of(&words[..count]), None, "{n} {wrong}");
        }
    }
}

/// Who may ask for what: names of the internet, names of here, or none.
#[test]
fn a_name_is_a_way_out() {
    let mut rig = Rig::new(&about([SERVER, OTHER, [0; 4]]));
    let refused = Answer::Now(REFUSED, [0; 2], 0);
    for (n, rights, internet, home) in [
        (1, INTERNET, true, true),
        (2, AROUND, false, true),
        (3, INTERNET | AROUND, true, true),
        (4, 1, false, false),
        (5, 0, false, false),
    ] {
        let who = badge(n, 0, rights);
        for (name, may) in [
            ("secret.example.com", internet),
            ("printer.home.arpa", home),
            ("nas.internal", home),
            ("home.arpa.example", internet),
            ("printer.local", false),
            ("one..two", false),
            ("", false),
        ] {
            assert_eq!(rig.look(who, name) != refused, may, "{rights} {name}");
        }
        let hears = rig.ask(who, HEAR, &[EPOCH]) != refused;
        assert_eq!(hears, internet || home);
    }
    let who = badge(1, 0, INTERNET);
    for (label, words) in [(0, &[][..]), (3, &[]), (HEAR, &[]), (HEAR, &[EPOCH, 0])] {
        assert_eq!(rig.ask(who, label, words), refused);
    }
}

/// An app hears of its own questions alone, each once; and none that its
/// next instance didn't ask.
#[test]
fn each_hears_its_own() {
    let mut rig = Rig::new(&about([SERVER, OTHER, [0; 4]]));
    let (one, two) = (badge(1, 0, INTERNET), badge(2, 0, INTERNET));
    // Who hasn't asked has nothing to wait for, nor in another epoch.
    let another = Answer::Now(ANOTHER, [EPOCH, 0], 1);
    assert_eq!(rig.ask(one, HEAR, &[EPOCH]), another);
    let a = rig.number(one, "a.example.com");
    let b = rig.number(two, "b.example.com");
    assert_eq!(rig.ask(one, HEAR, &[EPOCH + 1]), another);
    assert_eq!(rig.ask(one, HEAR, &[EPOCH]), Answer::Later(1));
    assert_eq!(rig.ask(two, HEAR, &[EPOCH]), Answer::Later(2));
    assert!(rig.hears().is_none());
    for sent in rig.sends() {
        let last = if sent.first() == b"a" { 1 } else { 2 };
        rig.comes(sent.head, &sent.answer(&[[8, 8, 8, last]]));
    }
    for (app, number, last) in [(1, a, 1), (2, b, 2)] {
        let (who, heard) = rig.hears().unwrap();
        assert_eq!((who, heard.number, heard.network), (app, number, 1));
        let is = (Address::four([8, 8, 8, last]), false);
        assert!(heard.addresses().eq([is]));
    }
    assert!(rig.hears().is_none());

    // A second call takes the place of the first. What didn't arrive is said
    // to the next one.
    let c = rig.number(one, "c.example.com");
    assert_eq!(rig.ask(one, HEAR, &[EPOCH]), Answer::Later(1));
    let second = rig.handle(one, HEAR, &[EPOCH]);
    assert_eq!(second, (Answer::Later(1), Some(1)));
    let sent = rig.sends().remove(0);
    rig.comes(sent.head, &sent.answer(&[]));
    let (app, heard) = rig.names.answers().unwrap();
    assert_eq!((app, heard.number), (1, c));
    for went in [None, Some(HandedOver::Nobody), Some(HandedOver::Kept)] {
        rig.names.arrived(app, c, went);
        assert!(rig.hears().is_none());
        assert_eq!(rig.ask(one, HEAR, &[EPOCH]), Answer::Later(1));
    }
    assert_eq!(rig.hears(), Some((1, heard)));

    // The next instance: a call that waited is over, and a question too.
    rig.number(one, "d.example.com");
    assert_eq!(rig.ask(one, HEAR, &[EPOCH]), Answer::Later(1));
    let next = badge(1, 1, INTERNET);
    assert_eq!(rig.ask(next, HEAR, &[EPOCH]), another);
    let (words, count) = look(b"e.example.com", Kind::Four).unwrap();
    let (answer, ends) = rig.handle(next, LOOK, &words[..count]);
    assert!(matches!(answer, Answer::Now(DONE, _, 2)) && ends == Some(1));
    let sent = rig.sends();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].first(), b"e");
    assert_eq!(rig.ask(one, HEAR, &[EPOCH]), another);

    for _ in 1..MOST_OPEN {
        rig.number(next, "f.example.com");
    }
    assert_eq!(
        rig.look(next, "g.example.com"),
        Answer::Now(FULL, [EPOCH, 0], 1)
    );
}

/// Of an address at home the app is told that it is, and of one at which
/// nobody else can be it is told nothing.
#[test]
fn an_address_at_home_is_said_to_be() {
    let mut rig = Rig::new(&about([SERVER, [0; 4], [0; 4]]));
    let who = badge(3, 0, INTERNET);
    let mut ask = |all: &[[u8; 4]]| {
        rig.number(who, "a.example.com");
        rig.ask(who, HEAR, &[EPOCH]);
        let sent = rig.sends().remove(0);
        rig.comes(sent.head, &sent.answer(all));
        rig.hears().unwrap().1
    };
    let heard = ask(&[
        [127, 0, 0, 1],
        [192, 168, 7, 1],
        [192, 168, 7, 255],
        [8, 8, 8, 8],
        [192, 168, 7, 20],
        [10, 1, 1, 1],
        [0, 0, 0, 0],
    ]);
    let is = [
        ([192, 168, 7, 1], true),
        ([8, 8, 8, 8], false),
        ([10, 1, 1, 1], true),
    ];
    let is = is.map(|(address, around)| (Address::four(address), around));
    assert!(heard.addresses().eq(is), "{heard:?}");
    let heard = ask(&[[192, 168, 7, 0], [192, 168, 7, 20]]);
    assert_eq!((heard.told, heard.around), (Told::Nothing(60), 0));
}

/// The stack can't make this cell read what isn't there, or give back what it
/// doesn't have.
#[test]
fn a_stack_that_says_what_cannot_be() {
    let most = MOST_APP_SLOTS as u8;
    for (many, good) in [
        (0, false),
        (1, false),
        (2, true),
        (most, true),
        (most + 1, false),
    ] {
        assert_eq!(Post::new(many).is_some(), good);
    }
    for many in [0, 1, 33, 255] {
        assert!(Post::new(many).is_none());
    }
    let mut rig = Rig::new(&about([SERVER, [0; 4], [0; 4]]));
    assert_eq!(rig.back(0, Done::Filled(40)), Err(Broken));
    assert!(rig.sends().is_empty());
    for slot in [SLOTS / 2, SLOTS, 32, 255] {
        assert_eq!(rig.back(slot, Done::Filled(40)), Err(Broken));
    }
    for how in [Done::Filled(HEAD as u16 - 1), Done::Filled(0), Done::Sent] {
        assert!(Rig::new(&about([SERVER; 3])).back(0, how).is_err());
        assert_eq!(rig.back(0, how), Err(Broken));
        rig.stack.empty.retain(|slot| *slot != 0);
        assert!(rig.sends().is_empty());
    }
    // One that is as long as a slot, and one for no socket.
    let who = badge(1, 0, INTERNET);
    rig.number(who, "a.example.com");
    rig.ask(who, HEAR, &[EPOCH]);
    let sent = rig.sends().remove(0);
    let mut long = sent.answer(&[[8, 8, 8, 8]]);
    long.resize(2048 - HEAD, 0);
    rig.comes(sent.head, &long);
    long.truncate(LONGEST + 1);
    rig.comes(sent.head, &long);
    let nobodys = Head {
        socket: 99,
        ..sent.head
    };
    rig.comes(nobodys, &sent.answer(&[[8, 8, 8, 8]]));
    assert!(rig.hears().is_none());
    rig.comes(sent.head, &sent.answer(&[[8, 8, 8, 8]]));
    assert!(rig.hears().is_some());
}

#[test]
fn what_is_known_ends() {
    let mut known = Known::new(HZ);
    let name = |n: usize| {
        let text = std::format!("n{n}.example.com");
        Name::of(text.as_bytes()).unwrap()
    };
    let heard = |told, network| Heard {
        epoch: 1,
        network,
        number: 1,
        told,
        around: 0,
    };
    let has = |seconds| {
        let all = [Address::four([8, 8, 8, 8])].into_iter();
        Told::Addresses(Addresses::of(all, seconds).unwrap())
    };
    for (told, seconds) in [
        (has(60), 60),
        (has(0), 5),
        (has(u32::MAX), 3600),
        (Told::Nothing(0), 5),
        (Told::Nothing(9999), 300),
        (Told::Nobody, 0),
        (Told::Strange, 0),
        (Told::Longer, 0),
    ] {
        known.forget();
        known.put((name(1), Kind::Four), heard(told, 1), 10);
        let end = 10 + seconds * HZ;
        let get = |at| known.get(&name(1), Kind::Four, at);
        assert_eq!(get(end - 1).is_some(), seconds != 0, "{told:?}");
        assert_eq!(get(end), None);
        assert_eq!(known.get(&name(2), Kind::Four, 10), None);
        assert_eq!(known.get(&name(1), Kind::Six, 10), None);
    }
    // Who ends first goes, and a name has one place.
    known.forget();
    for n in 0..MOST_KNOWN {
        let told = has(if n == 7 { 50 } else { 100 });
        known.put((name(n), Kind::Four), heard(told, 1), 0);
    }
    known.put((name(3), Kind::Four), heard(has(200), 1), 0);
    known.put((name(99), Kind::Four), heard(has(100), 1), 0);
    let there = |known: &Known| {
        let is = |n: &usize| known.get(&name(*n), Kind::Four, 1).is_some();
        (0..100).filter(is).collect::<Vec<_>>()
    };
    let all = (0..MOST_KNOWN).filter(|n| *n != 7).chain([99]);
    assert_eq!(there(&known), all.collect::<Vec<_>>());
    // Another network: all of that may be otherwise.
    known.put((name(5), Kind::Four), heard(has(100), 2), 0);
    assert_eq!(there(&known), [5]);
}

struct Chance(u64);

impl Chance {
    fn below(&mut self, below: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) % below
    }
}

/// Many apps, servers that are slow, silent or can't help, answers that are
/// damaged, twice, or a guess, and networks that change. Each question ends
/// once, in its time, and with the right answer or none. The sockets come to
/// an end with their uses.
#[test]
fn whatever_the_network_does() {
    let mut chance = Chance(0x1234_5678_9abc_def1);
    let mut rig = Rig::new(&about([SERVER, OTHER, [0; 4]]));
    let mut open: BTreeMap<(usize, u64), u64> = BTreeMap::new();
    let mut waits: BTreeSet<usize> = BTreeSet::new();
    let mut way: Vec<(u64, Head, Vec<u8>)> = vec![];
    let (mut good, mut none, mut strange) = (0, 0, 0);
    let end = 400 * HZ;
    while rig.now < end || !open.is_empty() {
        assert!(rig.now < end + 9 * HZ, "{open:?}");
        let app = chance.below(6) as usize;
        let who = badge(app as u64, 0, INTERNET);
        // Which address a name has is in the name.
        let host = chance.below(200);
        let name = std::format!("h{host}-{app}.example.com");
        if rig.now < end && chance.below(3) == 0 {
            match rig.look(who, &name) {
                Answer::Now(DONE, [_, number], 2) => {
                    assert!(open.insert((app, number), rig.now).is_none());
                }
                other => assert_eq!(other, Answer::Now(FULL, [EPOCH, 0], 1)),
            }
        }
        for app in 0..6 {
            let asks = open.keys().any(|(a, _)| *a == app);
            if asks && waits.insert(app) {
                let who = badge(app as u64, 0, INTERNET);
                assert_eq!(rig.ask(who, HEAR, &[EPOCH]), Answer::Later(app));
            }
        }
        rig.stack.keeps = chance.below(9) as usize;
        for sent in rig.sends() {
            let first = std::string::String::from_utf8(sent.first()).unwrap();
            let (host, app) = first[1..].split_once('-').unwrap();
            let address = [8, app.parse().unwrap(), 8, host.parse().unwrap()];
            let mut answer = sent.answer(&[address]);
            let mut later = rig.now + 1 + chance.below(300);
            match chance.below(12) {
                0 => continue,
                1 => later += 3 * HZ,
                2 => answer[3] |= 5,
                3 => {
                    // Anything but the number: an answer that is somebody
                    // else's has all the rest wrong too.
                    let at = 2 + chance.below(answer.len() as u64 - 6) as usize;
                    answer.truncate(at);
                }
                4 => way.push((later + 5, sent.head, answer.clone())),
                5 => {
                    let mut guess = sent.answer(&[[6, 6, 6, 6]]);
                    guess[0] ^= 1 + chance.below(255) as u8;
                    way.push((rig.now + 1, sent.head, guess));
                }
                _ => {}
            }
            way.push((later, sent.head, answer));
        }
        let now = rig.now;
        let mut on = vec![];
        for (at, head, message) in core::mem::take(&mut way) {
            let there = rig.stack.open.contains_key(&head.socket);
            if at > now {
                on.push((at, head, message));
            } else if there && !rig.stack.empty.is_empty() {
                rig.comes(head, &message);
            }
        }
        way = on;
        while let Some((app, heard)) = rig.hears() {
            assert!(waits.remove(&app));
            // It was asked, and is heard of once.
            let asked = open.remove(&(app, heard.number)).unwrap();
            assert!(rig.now - asked <= 8 * HZ + 50);
            match heard.told {
                Told::Addresses(all) => {
                    let [eight, whose, also, _] = all.all()[0].as_four().unwrap();
                    assert_eq!((eight, usize::from(whose), also), (8, app, 8));
                    good += 1;
                }
                Told::Nobody => none += 1,
                Told::Strange => strange += 1,
                other => panic!("{other:?}"),
            }
        }
        if chance.below(3000) == 0 {
            let servers = [[SERVER, OTHER, [0; 4]], [OTHER, [0; 4], [0; 4]]];
            let servers = servers[chance.below(2) as usize];
            rig.names.network(Some(&about(servers)), rig.now);
        }
        rig.now += 1 + chance.below(50);
    }
    assert!(good > 1000 && none > 0, "{good} {none} {strange}");
    assert_eq!(rig.names.questions.strange, strange);
}
