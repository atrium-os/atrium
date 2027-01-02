//! Questions on their way: whom they go to, by what, and how they end.

#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]

extern crate std;

use crate::message::{Kind, MOST_QUESTION};
use crate::name::Name;
use crate::questions::{Questions, Send, Sockets, Told, MOST_OPEN, SOCKETS};
use crate::MOST_APPS;
use columen_filter::address::Address;
use columen_rt::secret::Secret;
use std::boxed::Box;
use std::collections::{BTreeMap, BTreeSet};
use std::vec;
use std::vec::Vec;

/// The counts in a second.
const HZ: u64 = 1000;
const FIRST: Address = Address::six([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 10, 0, 0, 1]);
const SECOND: Address = Address::six([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 10, 0, 0, 2]);
const THIRD: Address = Address::six([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 10, 0, 0, 3]);
const THREE: [Option<Address>; 3] = [Some(FIRST), Some(SECOND), Some(THIRD)];

/// The sockets that are open, and to whom.
#[derive(Default)]
struct Opened {
    open: BTreeMap<u64, Address>,
    ever: u64,
    /// How many may be open.
    most: usize,
}

impl Sockets for Opened {
    fn open(&mut self, server: Address) -> Option<u64> {
        if self.open.len() >= self.most {
            return None;
        }
        self.ever += 1;
        self.open.insert(self.ever, server);
        Some(self.ever)
    }

    fn close(&mut self, number: u64) {
        assert!(self.open.remove(&number).is_some(), "it was not open");
    }
}

struct Rig {
    all: Questions,
    sockets: Opened,
    now: u64,
}

/// A question as it was sent.
#[derive(Clone)]
struct Sent {
    to: Send,
    bytes: Vec<u8>,
}

impl Sent {
    fn number(&self) -> [u8; 2] {
        [self.bytes[0], self.bytes[1]]
    }

    /// The name as it was asked, with its letters.
    fn name(&self) -> &[u8] {
        let end = self.bytes[12..].iter().position(|b| *b == 0).unwrap();
        &self.bytes[12..=12 + end]
    }

    /// The answer to it: what it says, and how the letters come back. With
    /// cookies it ends with ours, which are its last eight bytes or have the
    /// server's after them, and the server's.
    fn answer(&self, code: u8, address: Option<[u8; 4]>, (small, cookie): (bool, bool)) -> Vec<u8> {
        let name = self.name().to_vec();
        let question = 12 + name.len() + 4;
        let mut m = self.bytes[..question].to_vec();
        m[2] = 0x81;
        m[3] = 0x80 | code;
        m[7] = u8::from(address.is_some());
        if small {
            m[12..12 + name.len()].make_ascii_lowercase();
        }
        if let Some(address) = address {
            m.extend([0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
            m.extend(address);
        }
        m[11] = u8::from(cookie);
        if cookie {
            // Root, 41, the size, no flags, 20 bytes: option 10 with 16.
            m.extend([0, 0, 41, 4, 208, 0, 0, 0, 0, 0, 20, 0, 10, 0, 16]);
            let ours = question + 11 + 4;
            m.extend(&self.bytes[ours..ours + 8]);
            m.extend(*b"theirown");
        }
        m
    }

    fn good(&self) -> Vec<u8> {
        self.answer(0, Some([1, 2, 3, 4]), (false, false))
    }
}

impl Rig {
    fn new(servers: [Option<Address>; 3]) -> Rig {
        let table = Box::leak(Box::new([[None; MOST_OPEN]; MOST_APPS]));
        let mut all = Questions::new(table, Secret([3, 4]), 0, HZ);
        all.network(servers, true, 0);
        let sockets = Opened {
            most: SOCKETS,
            ..Opened::default()
        };
        Rig {
            all,
            sockets,
            now: 0,
        }
    }

    fn look(&mut self, app: usize) -> Option<u64> {
        let name = Name::of(b"www.example.com").unwrap();
        self.all.look(app, name, Kind::Four, self.now)
    }

    fn has_told(&self, app: usize) -> bool {
        self.all.is_over(app).is_some()
    }

    fn told(&mut self, app: usize) -> Option<(u64, Told)> {
        let told = self.all.is_over(app)?;
        self.all.heard(app, told.0);
        Some(told)
    }

    /// All that is to be sent now. Each goes to whom its socket is for.
    fn sends(&mut self) -> Vec<Sent> {
        self.all.is_late(self.now);
        let mut sent = vec![];
        let mut room = [0; MOST_QUESTION];
        while let Some(to) = self.all.send(&mut room, &mut self.sockets, self.now) {
            assert_eq!(self.sockets.open[&to.socket], to.server);
            let bytes = room[..to.length].to_vec();
            sent.push(Sent { to, bytes });
            assert!(sent.len() <= MOST_APPS * MOST_OPEN, "it sends for ever");
        }
        sent
    }

    fn one(&mut self) -> Sent {
        let mut sent = self.sends();
        assert_eq!(sent.len(), 1);
        sent.remove(0)
    }

    /// On to when there is something to do.
    fn wait(&mut self) {
        let next = self.all.next(true);
        assert!(next > self.now && next < u64::MAX, "{next} at {}", self.now);
        self.now = next;
    }

    fn came(&mut self, to: &Sent, bytes: &[u8]) {
        self.all.came(to.to.socket, bytes, self.now);
    }
}

fn has(told: Option<(u64, Told)>, number: u64) -> bool {
    matches!(told, Some((n, Told::Addresses(all)))
        if n == number && all.all() == [Address::four([1, 2, 3, 4])])
}

#[test]
fn an_answer_is_told_to_who_asked() {
    let mut rig = Rig::new(THREE);
    assert_eq!(rig.all.next(true), u64::MAX);
    let (one, two) = (rig.look(3).unwrap(), rig.look(5).unwrap());
    assert_eq!(rig.all.next(true), 0);
    let sent = rig.sends();
    assert_eq!(sent.len(), 2);
    assert!(sent.iter().all(|sent| sent.to.server == FIRST));
    assert_ne!(sent[0].to.socket, sent[1].to.socket);
    assert!(rig.sends().is_empty());
    // One's answer is nothing to the other.
    rig.came(&sent[1], &sent[0].good());
    assert!(!rig.has_told(3) && !rig.has_told(5));
    rig.came(&sent[0], &sent[0].good());
    assert!(rig.has_told(3) && !rig.has_told(5));
    assert_eq!(rig.told(5), None);
    assert!(has(rig.told(3), one));
    assert_eq!(rig.told(3), None);
    rig.came(&sent[1], &sent[1].answer(3, None, (false, false)));
    assert!(matches!(rig.told(5), Some((n, Told::Nothing(_))) if n == two));
    assert_eq!(rig.all.next(true), u64::MAX);
}

/// When each is asked, if nobody answers: with three servers, and with one.
#[test]
fn nobody_answers() {
    let one = [Some(FIRST), None, None];
    for (servers, whom) in [
        (THREE, [FIRST, FIRST, SECOND, THIRD, FIRST]),
        (one, [FIRST; 5]),
        (
            [Some(FIRST), Some(SECOND), None],
            [FIRST, FIRST, SECOND, FIRST, FIRST],
        ),
    ] {
        let mut rig = Rig::new(servers);
        let number = rig.look(0).unwrap();
        let mut before: Option<Sent> = None;
        for (at, whom) in [0, 1, 3, 5, 7].into_iter().zip(whom) {
            assert_eq!(rig.now, at * HZ);
            let sent = rig.one();
            assert_eq!(sent.to.server, whom);
            if let Some(before) = before.filter(|before| before.to.server == whom) {
                // The same again, or somebody who guesses has two to hit.
                assert_eq!((before.to, before.bytes), (sent.to, sent.bytes.clone()));
            }
            before = Some(sent);
            assert!(!rig.has_told(0));
            rig.wait();
        }
        assert_eq!(rig.now, 8 * HZ);
        assert!(rig.sends().is_empty());
        assert_eq!(rig.told(0), Some((number, Told::Nobody)));
        assert_eq!(rig.all.next(true), u64::MAX);
        assert_eq!(rig.all.nobody, 1);
    }
}

/// While nothing can be sent, a question's turn to be asked again waits, and
/// does not come twice; its time goes on.
#[test]
fn what_cannot_be_sent_waits() {
    let mut rig = Rig::new(THREE);
    rig.look(0).unwrap();
    let first = rig.one();
    rig.now = HZ;
    for _ in 0..100 {
        rig.all.is_late(rig.now);
        assert!(!rig.has_told(0));
        assert_eq!(rig.all.next(false), 8 * HZ);
    }
    assert!(rig.all.next(true) <= rig.now);
    let again = rig.one();
    assert_eq!((again.to, again.bytes), (first.to, first.bytes));
    rig.now = 3 * HZ;
    rig.all.is_late(rig.now);
    rig.now = 8 * HZ;
    rig.all.is_late(rig.now);
    assert!(matches!(rig.told(0), Some((_, Told::Nobody))));
}

/// With two questions, what is to be done first is next.
#[test]
fn the_first_to_be_done_is_next() {
    let mut rig = Rig::new(THREE);
    rig.look(0).unwrap();
    rig.one();
    let first = rig.all.next(true);
    rig.now = first / 2;
    rig.look(1).unwrap();
    rig.one();
    assert_eq!(rig.all.next(true), first);
    assert_eq!(rig.all.next(false), 8 * HZ);
}

/// Who can't help is passed over at once, and nobody is asked twice for it.
/// There is always an end, and never a time to do something that is past.
#[test]
fn who_cannot_help_is_passed_over() {
    for refuses in [true, false] {
        let mut rig = Rig::new(THREE);
        let number = rig.look(0).unwrap();
        for whom in [FIRST, SECOND, THIRD] {
            let sent = rig.one();
            assert_eq!(sent.to.server, whom);
            if refuses {
                rig.came(&sent, &sent.answer(5, None, (false, false)));
            } else {
                rig.all.unreachable(sent.to.socket, rig.now);
            }
        }
        assert!(rig.sends().is_empty());
        assert_eq!(rig.told(0), Some((number, Told::Nobody)));
    }
    // Two can't help, and the others say nothing.
    let mut rig = Rig::new(THREE);
    rig.look(0).unwrap();
    for _ in 0..2 {
        let sent = rig.one();
        rig.all.unreachable(sent.to.socket, rig.now);
    }
    assert_eq!(rig.one().to.server, THIRD);
    rig.wait();
    assert_eq!(rig.one().to.server, FIRST);
    rig.wait();
    assert!(rig.sends().is_empty());
    assert_eq!((rig.now, rig.all.next(true)), (3 * HZ, u64::MAX));
    assert!(matches!(rig.told(0), Some((_, Told::Nobody))));
}

/// Somebody who guesses has so many tries at a question, and no more.
#[test]
fn a_question_that_is_guessed_at_is_given_up() {
    let mut rig = Rig::new(THREE);
    let number = rig.look(0).unwrap();
    let sent = rig.one();
    let mut guess = sent.good();
    for nth in 0..4u8 {
        assert!(!rig.has_told(0));
        guess[1] = sent.bytes[1] ^ (nth + 1);
        rig.came(&sent, &guess);
    }
    assert_eq!(rig.told(0), Some((number, Told::Strange)));
    assert_eq!(rig.all.strange, 1);
    rig.came(&sent, &sent.good());
    assert!(!rig.has_told(0));
}

/// An answer that is late, to what was on that socket before, is no guess.
#[test]
fn a_late_answer_is_no_guess() {
    let mut rig = Rig::new([Some(FIRST), None, None]);
    // Only as many sockets as a question needs.
    rig.sockets.most = 1;
    rig.look(0).unwrap();
    let before = rig.one();
    rig.came(&before, &before.good());
    assert!(rig.told(0).is_some());
    let number = rig.look(0).unwrap();
    let sent = rig.one();
    assert_eq!(sent.to.socket, before.to.socket);
    for _ in 0..9 {
        rig.came(&sent, &before.good());
    }
    assert!(!rig.has_told(0));
    rig.came(&sent, &sent.good());
    assert!(has(rig.told(0), number));
}

/// A server that doesn't repeat which letters are large is believed the second
/// time, and from then on. Another network's servers are not.
#[test]
fn small_letters_twice() {
    let mut rig = Rig::new(THREE);
    for (times, less) in [(2, 1), (1, 1)] {
        let number = rig.look(0).unwrap();
        for nth in 1..=times {
            let sent = rig.one();
            assert_eq!(sent.to.server, FIRST);
            let small = sent.answer(0, Some([1, 2, 3, 4]), (true, false));
            rig.came(&sent, &small);
            assert_eq!(rig.has_told(0), nth == times);
        }
        assert!(has(rig.told(0), number));
        assert_eq!(rig.all.less, less);
    }
    rig.all.network(THREE, false, rig.now);
    rig.look(0).unwrap();
    let sent = rig.one();
    rig.came(&sent, &sent.answer(0, Some([1, 2, 3, 4]), (true, false)));
    assert!(!rig.has_told(0));
    // By another number: who guessed the first has to guess again.
    assert_ne!(rig.one().number(), sent.number());
    // Another network in the middle of it: that is another one's first.
    rig.all.network(THREE, false, rig.now);
    let sent = rig.one();
    rig.came(&sent, &sent.answer(0, Some([1, 2, 3, 4]), (true, false)));
    assert!(!rig.has_told(0));
}

/// A server that says our word again is not believed without it, but for the
/// second time. Then it is as one that knows nothing of cookies.
#[test]
fn a_cookie_that_is_forgotten() {
    let mut rig = Rig::new(THREE);
    let ask = |rig: &mut Rig, cookies: &[bool]| {
        let number = rig.look(0).unwrap();
        for (nth, cookie) in cookies.iter().enumerate() {
            assert!(!rig.has_told(0), "{nth}");
            let sent = rig.one();
            rig.came(&sent, &sent.answer(0, Some([1, 2, 3, 4]), (false, *cookie)));
        }
        assert!(has(rig.told(0), number));
    };
    ask(&mut rig, &[false]);
    ask(&mut rig, &[true]);
    ask(&mut rig, &[false, true]);
    assert_eq!(rig.all.less, 0);
    ask(&mut rig, &[false, false]);
    assert_eq!(rig.all.less, 1);
    ask(&mut rig, &[false]);
    ask(&mut rig, &[true]);
    ask(&mut rig, &[false]);
}

/// A server that wants another word of its own has it once, and is passed over
/// if it goes on.
#[test]
fn a_server_that_always_wants_another_cookie() {
    // 23 is one times 16, which the options have, and 7.
    let another = |sent: &Sent| {
        let mut again = sent.answer(7, None, (false, true));
        again[12 + sent.name().len() + 4 + 5] = 1;
        again
    };
    let mut rig = Rig::new(THREE);
    rig.look(0).unwrap();
    for whom in [FIRST, FIRST, SECOND] {
        let sent = rig.one();
        assert_eq!(sent.to.server, whom);
        rig.came(&sent, &another(&sent));
        assert!(!rig.has_told(0));
    }
    // Another network's first server has it once too.
    rig.all.network(THREE, false, rig.now);
    for _ in 0..2 {
        let sent = rig.one();
        assert_eq!(sent.to.server, FIRST);
        rig.came(&sent, &another(&sent));
    }
    assert_eq!(rig.one().to.server, SECOND);
}

/// The server's word goes back to it, and to nobody else.
#[test]
fn a_servers_word_goes_to_itself() {
    let mut rig = Rig::new(THREE);
    rig.look(0).unwrap();
    let sent = rig.one();
    let has = |sent: &Sent| sent.bytes.windows(8).any(|w| w == b"theirown");
    assert!(!has(&sent));
    rig.came(&sent, &sent.answer(5, None, (false, true)));
    let other = rig.one();
    assert!(other.to.server == SECOND && !has(&other));
    rig.look(1).unwrap();
    let again = rig.one();
    assert!(again.to.server == FIRST && has(&again));
}

/// Each question has its own number and letters, and a socket serves eight
/// and is closed then. None is open beyond what there may be.
#[test]
fn a_socket_serves_eight() {
    let mut rig = Rig::new(THREE);
    let (mut numbers, mut letters) = (BTreeSet::new(), BTreeSet::new());
    let mut uses: BTreeMap<u64, u32> = BTreeMap::new();
    let mut order = vec![];
    for _ in 0..800 {
        rig.look(0).unwrap();
        let sent = rig.one();
        numbers.insert(sent.number());
        letters.insert(sent.name().to_vec());
        *uses.entry(sent.to.socket).or_default() += 1;
        order.push(sent.to.socket);
        rig.came(&sent, &sent.good());
        rig.told(0).unwrap();
        assert!(rig.sockets.open.len() <= 4);
    }
    assert!(numbers.len() > 780 && letters.len() > 700);
    assert!(uses.values().all(|uses| *uses <= 8));
    assert!(uses.values().filter(|uses| **uses < 8).count() <= 4);
    // Drawn, and not in turn.
    let other = order.windows(2).filter(|two| two[0] != two[1]).count();
    assert!((500..700).contains(&other), "{other}");
}

/// Every app asks as much as it may: each question goes out in its time, by a
/// socket that has no other, and none is lost. Nobody waits for one who asks
/// a lot.
#[test]
fn all_ask_at_once() {
    let mut rig = Rig::new(THREE);
    for _ in 0..MOST_OPEN {
        rig.look(0).unwrap();
    }
    assert_eq!(rig.look(0), None);
    for app in 1..MOST_APPS {
        rig.look(app).unwrap();
    }
    let sent = rig.sends();
    assert_eq!(sent.len(), SOCKETS);
    let sockets: BTreeSet<u64> = sent.iter().map(|s| s.to.socket).collect();
    assert_eq!(sockets.len(), SOCKETS);
    for sent in &sent {
        rig.came(sent, &sent.good());
    }
    // Each app had one of its own among them.
    assert!((0..MOST_APPS).all(|app| rig.has_told(app)));
    let mut answered = sent.len();
    while answered < MOST_OPEN + MOST_APPS - 1 {
        rig.wait();
        for sent in rig.sends() {
            rig.came(&sent, &sent.good());
            answered += 1;
        }
    }
    assert!(rig.now < HZ, "{}", rig.now);
    let told = (0..MOST_APPS).map(|app| core::iter::from_fn(|| rig.told(app)).count());
    let told: Vec<usize> = told.collect();
    assert_eq!(told[0], MOST_OPEN);
    assert!(told[1..].iter().all(|told| *told == 1));
}

/// Another network: who is asked already is asked of its servers, and what
/// comes for the sockets of the one before is nothing.
#[test]
fn another_network_is_asked_anew() {
    let mut rig = Rig::new(THREE);
    let number = rig.look(0).unwrap();
    let before = rig.one();
    rig.now = HZ / 2;
    rig.all.network([Some(THIRD), None, None], false, rig.now);
    rig.came(&before, &before.good());
    assert!(!rig.has_told(0));
    let sent = rig.one();
    assert_eq!(sent.to.server, THIRD);
    // Those of the network before are closed by now.
    assert!(rig.sockets.open.values().all(|server| *server == THIRD));
    rig.came(&sent, &sent.good());
    assert!(has(rig.told(0), number));
    // Guesses at what it had there don't count here.
    let number = rig.look(0).unwrap();
    for server in [FIRST, SECOND] {
        rig.all.network([Some(server), None, None], false, rig.now);
        let sent = rig.one();
        for nth in 1..4u8 {
            let mut guess = sent.good();
            guess[1] ^= nth;
            rig.came(&sent, &guess);
        }
        assert!(!rig.has_told(0));
    }
    rig.all.network([Some(THIRD), None, None], false, rig.now);
    let sent = rig.one();
    rig.came(&sent, &sent.good());
    assert!(has(rig.told(0), number));
    // What the one before said and the app hasn't heard of is no answer here,
    // and without the time for another there is none.
    let number = rig.look(0).unwrap();
    let sent = rig.one();
    rig.came(&sent, &sent.good());
    assert!(rig.has_told(0));
    rig.all.network([Some(FIRST), None, None], false, rig.now);
    assert!(!rig.has_told(0));
    let sent = rig.one();
    assert_eq!(sent.to.server, FIRST);
    rig.came(&sent, &sent.good());
    assert!(rig.has_told(0));
    rig.now += 9 * HZ;
    rig.all.network([Some(THIRD), None, None], false, rig.now);
    assert!(matches!(rig.told(0), Some((n, Told::Nobody)) if n == number));
    // None at all: it ends all the same, and looks seldom.
    rig.all.network([None; 3], true, rig.now);
    rig.sockets.open.clear();
    let asked = rig.now;
    rig.look(0).unwrap();
    let mut looks = 0;
    while !rig.has_told(0) {
        assert!(rig.sends().is_empty());
        if !rig.has_told(0) {
            rig.wait();
        }
        looks += 1;
    }
    assert!(looks < 40, "{looks}");
    assert_eq!(rig.now, asked + 8 * HZ);
}

/// What a question of somebody who is gone had is free for others.
#[test]
fn who_is_gone_has_no_socket() {
    let mut rig = Rig::new(THREE);
    for _ in 0..3 * SOCKETS {
        rig.look(0).unwrap();
        let _ = rig.one();
        rig.all.forget(0);
        assert!(rig.sends().is_empty());
    }
}

/// Who begins anew has none of the questions before, nor their answers.
#[test]
fn another_instance_has_none() {
    let mut rig = Rig::new(THREE);
    let (one, _) = (rig.look(0).unwrap(), rig.look(1).unwrap());
    let sent = rig.sends();
    rig.all.forget(0);
    let two = rig.look(0).unwrap();
    assert!(two > one);
    for sent in &sent {
        rig.came(sent, &sent.good());
    }
    assert!(!rig.has_told(0) && rig.has_told(1));
    let sent = rig.one();
    rig.came(&sent, &sent.good());
    assert!(has(rig.told(0), two));
}
