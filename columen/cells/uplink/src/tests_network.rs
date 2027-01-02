//! The whole against a network in software, which loses, doubles, delays and
//! reorders what is sent, and in which others tell lies.
#![allow(clippy::indexing_slicing, clippy::unwrap_used, clippy::panic)]
#![allow(clippy::arithmetic_side_effects, clippy::as_conversions)]

use crate::arp::{self, Arp};
use crate::dhcp::Grant;
use crate::tests::{sent, Reply, THEM, US};
use crate::uplink::{Say, Uplink};
use crate::*;
use columen_filter::address::Address;
use columen_filter::frames::{self, Form, DECLINES};
use columen_filter::proof::Proof;
use columen_rt::secret::Secret;
use std::collections::BTreeMap;

const FORGER: Hardware = [2, 0, 0, 0, 6, 6];
const SECRET: Secret = Secret([1, 2]);

struct Random(u64);

impl Random {
    fn below(&mut self, most: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) % most
    }

    fn is(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

/// One who gives addresses, and passes on what is for elsewhere.
#[derive(Clone)]
struct Server {
    card: Hardware,
    address: Four,
    next: u8,
    lasts: u32,
    /// What it says: until when an address is ours.
    ours: BTreeMap<Four, u64>,
    is_up: bool,
}

impl Server {
    fn new(net: u8, lasts: u32) -> Server {
        Server {
            card: [THEM[0], 0, 0, 0, net, 1],
            address: [10, 0, net, 1],
            next: 20,
            lasts,
            ours: BTreeMap::new(),
            is_up: true,
        }
    }

    /// As RFC 2131 §4.3 has it.
    fn answers(&mut self, now: u64, frame: &[u8]) -> Option<Reply> {
        let sent = sent(frame);
        let option = |kind| {
            let mut all = sent.options.iter();
            all.find(|(other, _)| *other == kind)
                .map(|(_, bytes)| bytes.clone())
        };
        let four = |kind| option(kind).map(|bytes| Four::try_from(&bytes[..]).unwrap());
        if !self.is_up || sent.to != self.card && sent.to != ALL_CARDS {
            return None;
        }
        let reply = |kind, address, lasts| {
            let reply = Reply::new(kind, sent.number, address, self.address, lasts);
            Some(Reply {
                from: self.card,
                ..reply
            })
        };
        match option(53).unwrap()[..] {
            [1] => reply(2, [10, 0, self.address[2], self.next], self.lasts),
            [3] => {
                let (by, asked) = (four(54), four(50));
                if by.is_some_and(|by| by != self.address) {
                    return None;
                }
                let address = asked.unwrap_or(sent.ours);
                let known = self.ours.get(&address).is_some_and(|until| *until > now);
                let new = by.is_some() && address == [10, 0, self.address[2], self.next];
                if known || new {
                    let until = now + u64::from(self.lasts) * 1000;
                    self.ours.insert(address, until);
                    return reply(5, address, self.lasts);
                }
                let mut no = reply(6, NOBODY, 0)?;
                no.options.truncate(2);
                Some(no)
            }
            [4] => {
                assert_eq!(four(54).is_some(), four(50).is_some());
                if four(54) == Some(self.address) {
                    self.ours.remove(&four(50).unwrap());
                    self.next += 1;
                }
                None
            }
            _ => panic!("a server is never told this"),
        }
    }
}

struct World {
    now: u64,
    random: Random,
    cell: Uplink,
    is_in: bool,
    servers: Vec<Server>,
    /// Others in the network, and who has what.
    hosts: BTreeMap<Four, Hardware>,
    /// What is under way to us.
    way: BTreeMap<(u64, u64), Vec<u8>>,
    count: u64,
    /// How many of a hundred are lost, or doubled, and how late they can be.
    loses: u64,
    late: u64,
    lies: bool,
    // What we said, and what the filter was told.
    arps: Vec<u64>,
    dhcps: Vec<u64>,
    declined: Option<u64>,
    asked: BTreeMap<Four, u64>,
    probed: BTreeMap<Four, Vec<u64>>,
    network: Option<(Grant, u64)>,
    known: BTreeMap<Four, Hardware>,
    claims: u32,
    lost: u32,
    numbers: Vec<u32>,
    /// What the filter has seen of who has our address, and how often it
    /// kept a frame back for that.
    proof: Proof,
    kept: u32,
}

impl World {
    fn new(seed: u64, servers: Vec<Server>) -> World {
        World {
            now: 0,
            random: Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1),
            cell: Uplink::new(US, SECRET, seed),
            is_in: false,
            hosts: servers.iter().map(|one| (one.address, one.card)).collect(),
            servers,
            way: BTreeMap::new(),
            count: 0,
            loses: 0,
            late: 1,
            lies: false,
            arps: vec![],
            dhcps: vec![],
            declined: None,
            asked: BTreeMap::new(),
            probed: BTreeMap::new(),
            network: None,
            known: BTreeMap::new(),
            claims: 0,
            lost: 0,
            numbers: vec![],
            proof: Proof::new(SECOND),
            kept: 0,
        }
    }

    fn comes(&mut self, frame: Vec<u8>) {
        let times = match self.random.is(self.loses) {
            true => self.random.below(2) * 2,
            false => 1,
        };
        for _ in 0..times {
            self.count += 1;
            let at = self.now + self.random.below(self.late);
            self.way.insert((at, self.count), frame.clone());
        }
    }

    /// Somebody who sees all that is sent, and says what suits them.
    fn lie(&mut self, number: u32, wants: Four) {
        let net = self.random.below(3) as u8;
        let pick = [10, 0, net, self.random.below(40) as u8];
        let about = [wants, pick][self.random.below(2) as usize];
        let (ours, _) = self.network.map_or((NOBODY, 0), |(g, _)| (g.address, 0));
        let frame = match self.random.below(6) {
            0 | 1 => {
                let kind = [2, 5, 6][self.random.below(3) as usize];
                let server = self.servers[0].address;
                let by = [pick, server][self.random.below(2) as usize];
                let address = [pick, ours][self.random.below(2) as usize];
                let mut reply = Reply::new(kind, number, address, by, self.random.below(90) as u32);
                reply.from = FORGER;
                reply.to = [US, ALL_CARDS][self.random.below(2) as usize];
                reply.frame()
            }
            2 => {
                let mut frame = Reply::new(5, number, pick, pick, 60).frame();
                let at = self.random.below(frame.len() as u64) as usize;
                frame[at] ^= 1 << self.random.below(8);
                frame.truncate(frame.len() - self.random.below(30) as usize);
                frame
            }
            kind => {
                let from = [about, NOBODY, ours][self.random.below(3) as usize];
                let to = [ours, about][self.random.below(2) as usize];
                let says = Arp {
                    asks: kind == 3,
                    from: (FORGER, from),
                    to,
                };
                arp::write(&says, [US, ALL_CARDS][self.random.below(2) as usize]).to_vec()
            }
        };
        self.comes(frame);
    }

    /// A frame of ours is on the cable.
    fn goes(&mut self, frame: &[u8]) {
        assert!(self.is_in);
        // The filter lets it out, by what it was told.
        let ours = self.network.map(|(grant, _)| Address::four(grant.address));
        let form = frames::out(frame, US, ours).unwrap();
        let four = self.address();
        match form {
            Form::Asks(address) => self.proof.asks(self.now, address, four),
            Form::Arp if !self.proof.may(self.now, four.unwrap()) => {
                self.kept += 1;
                self.cell.is_kept(self.now);
                return;
            }
            _ => {}
        }
        if form == Form::Declines {
            let before = self.declined.replace(self.now);
            assert!(before.is_none_or(|at| at + DECLINES * SECOND <= self.now));
        }
        let (mut number, mut wants) = (0, NOBODY);
        let reached = !self.random.is(self.loses);
        if frame[12..14] == [8, 6] {
            self.arps.push(self.now);
            wants = self.arp(frame, reached);
        } else {
            self.dhcps.push(self.now);
            let sent = sent(frame);
            number = sent.number;
            if self.numbers.last() != Some(&number) {
                assert!(!self.numbers.contains(&number), "said twice");
                self.numbers.push(number);
            }
            // Inside and outside only what is ours.
            let ours = self.network.map(|(grant, _)| grant.address);
            assert!(sent.ours == NOBODY || Some(sent.ours) == ours);
            assert!(sent.ip.0 == sent.ours);
            for at in 0..self.servers.len() {
                let now = self.now;
                let reply = self.servers[at].answers(now, frame).filter(|_| reached);
                if let Some(reply) = reply {
                    self.comes(reply.frame());
                }
            }
        }
        if self.lies && self.random.is(40) {
            self.lie(number, wants);
        }
    }

    fn arp(&mut self, frame: &[u8], reached: bool) -> Four {
        let to: Hardware = frame[..6].try_into().unwrap();
        let (from, address): (Four, Four) = (
            frame[28..32].try_into().unwrap(),
            frame[38..42].try_into().unwrap(),
        );
        assert_eq!(frame.len(), 42);
        assert_eq!((&frame[6..12], &frame[22..28]), (&US[..], &US[..]));
        let ours = self.network.map(|(grant, _)| grant.address);
        assert!(from == NOBODY || Some(from) == ours, "{from:?} {ours:?}");
        if frame[21] == 2 {
            assert_ne!(to, ALL_CARDS);
            assert_ne!(from, NOBODY);
            return NOBODY;
        }
        if from == NOBODY {
            self.probed.entry(address).or_default().push(self.now);
        }
        if address != from {
            self.asked.insert(address, self.now);
        }
        let card = self.hosts.get(&address).copied();
        let card = card.filter(|card| reached && [ALL_CARDS, *card].contains(&to));
        if let Some(card) = card {
            let says = Arp {
                asks: false,
                from: (card, address),
                to: from,
            };
            // A host answers a question of nobody too.
            let mut frame = arp::write(&says, US);
            frame[38..42].copy_from_slice(&from);
            self.comes(frame.to_vec());
        }
        address
    }

    fn says(&mut self, what: Say) {
        match what {
            Say::Sends(frame) => self.goes(frame.bytes()),
            Say::Network(grant, until) => {
                let before = self.network.replace((grant, until));
                let address = grant.address;
                self.proof.is_ours(Some(address));
                if before.is_none_or(|(before, _)| before.address != address) {
                    // Asked three times, and two seconds since the last.
                    let asked = &self.probed[&address];
                    let recent = asked.iter().filter(|at| **at + 5_000 > self.now);
                    assert!(recent.count() >= 3);
                    assert!(*asked.last().unwrap() + 2_000 <= self.now);
                    if !self.lies {
                        let has = |one: &Server| one.ours.contains_key(&address);
                        assert!(self.servers.iter().any(has), "nobody gave it");
                        // Its answers can all be lost, or too late.
                        let sure = self.loses == 0 && self.late < 500;
                        let has = self.hosts.contains_key(&address);
                        assert!(!(sure && has), "another has it");
                    }
                }
                // The filter forgets those around another network.
                let network = |grant: Grant| (grant.address, grant.bits, grant.router);
                if before.is_none_or(|(before, _)| network(before) != network(grant)) {
                    self.known.clear();
                }
                if !self.lies {
                    // Nobody else can have got it by then.
                    let gives = self.servers.iter().filter_map(|one| one.ours.get(&address));
                    assert!(until <= *gives.max().unwrap(), "longer than it was given");
                }
            }
            Say::Lost => {
                assert!(self.network.take().is_some());
                (self.lost, self.known) = (self.lost + 1, BTreeMap::new());
            }
            Say::Neighbour(address, Some(card)) => {
                if self.known.get(&address) == Some(&card) {
                    return;
                }
                let asked = self.asked[&address];
                assert!(self.now < asked + 1_000, "{address:?} {card:?}");
                let before = self.known.insert(address, card);
                // Never from one to another.
                assert!(before.is_none_or(|before| before == card));
            }
            Say::Neighbour(address, None) => {
                self.known.remove(&address);
            }
            Say::Claims(..) => self.claims += 1,
        }
    }

    fn settles(&mut self) {
        for turn in 0.. {
            assert!(turn < 300, "it never ends");
            let Some(what) = self.cell.step(self.now) else {
                break;
            };
            self.says(what);
        }
        assert!(self.cell.next() > self.now, "it would be asked forever");
        if let Some((_, until)) = self.network {
            assert!(self.now < until, "past its time");
        }
    }

    /// On to this time, by whatever comes next.
    fn until(&mut self, end: u64) {
        self.settles();
        loop {
            let way = self.way.keys().next().map_or(u64::MAX, |(at, _)| *at);
            let next = way.min(self.cell.next());
            if next > end {
                self.now = end;
                return;
            }
            self.now = next;
            if way == next {
                let (_, frame) = self.way.pop_first().unwrap();
                if self.is_in {
                    if let Some(address) = Some(&frame).filter(|frame| frame[12..14] == [8, 6]) {
                        let whose = frames::speaks_for(&address[14..], US);
                        if let Some(whose) = whose {
                            self.proof.claims(self.now, whose);
                        }
                    }
                    self.cell.heard(self.now, &frame);
                }
            }
            self.settles();
        }
    }

    fn on(&mut self, milliseconds: u64) {
        self.until(self.now + milliseconds);
    }

    fn cable(&mut self, is_in: bool) {
        if self.is_in != is_in {
            self.proof.forgets();
        }
        self.is_in = is_in;
        self.cell.cable(self.now, is_in);
        self.settles();
    }

    /// Another instance, which is told what the filter was.
    fn again(&mut self, began: u64) {
        self.cell = Uplink::new(US, SECRET, began);
        // What this one declines too early the filter keeps back, and the
        // server hears of it the next time.
        self.declined = None;
        // The filter asks anew for those that it knew.
        self.known.clear();
        if let Some((grant, until)) = self.network {
            let lasts = ((until - self.now) / 1000) as u32;
            let (address, bits, router) = (grant.address, grant.bits, grant.router);
            let had = Grant::had(address, bits, router, lasts);
            // In its last second there is nothing left to go on with.
            let Some(had) = had else {
                self.network = None;
                return self.cable(self.is_in);
            };
            self.cell.had(self.now, had);
        }
        self.cable(self.is_in);
    }

    fn address(&self) -> Option<Four> {
        self.network.map(|(grant, _)| grant.address)
    }

    /// Never more than that in a second, nor in a minute.
    fn is_quiet(&self) {
        for (all, second, minute) in [(&self.arps, 10, 400), (&self.dhcps, 4, 30)] {
            let within = |most: usize, time: u64| {
                all.windows(most + 1)
                    .all(|some| some[most] - some[0] >= time)
            };
            assert!(within(second, 1_000), "{second} in a second");
            assert!(within(minute, 60_000), "{minute} in a minute");
        }
    }
}

fn honest(lasts: u32) -> World {
    let mut world = World::new(1, vec![Server::new(2, lasts)]);
    world.cable(true);
    world
}

#[test]
fn an_honest_network_gives_an_address_and_the_router() {
    let mut world = honest(3600);
    world.on(3_999);
    assert_eq!(world.network, None, "it asks whether it is free first");
    world.on(1);
    assert_eq!(world.address(), Some([10, 0, 2, 20]));
    assert_eq!(
        world.known,
        BTreeMap::from([([10, 0, 2, 1], [2, 0, 0, 0, 2, 1])])
    );
    assert_eq!(world.network.unwrap().1, 3_600_000);
    // A month: it stays ours, and costs next to nothing.
    world.on(30 * 24 * 3_600_000);
    assert_eq!(world.lost, 0);
    assert!(
        world.dhcps.len() < 2 + 30 * 24 * 2 + 2,
        "{}",
        world.dhcps.len()
    );
    world.is_quiet();
}

#[test]
fn an_address_that_somebody_has_is_not_used() {
    let mut world = honest(3600);
    world.hosts.insert([10, 0, 2, 20], [2, 0, 0, 0, 2, 20]);
    world.hosts.insert([10, 0, 2, 21], [2, 0, 0, 0, 2, 21]);
    world.on(23_000);
    assert_eq!(world.network, None);
    world.on(1_100);
    assert_eq!(world.address(), Some([10, 0, 2, 22]));
    world.is_quiet();
}

#[test]
fn one_who_takes_our_address_later_is_told_and_we_stay() {
    let mut world = honest(3600);
    world.on(5_000);
    let (ours, before) = (world.address().unwrap(), world.arps.len());
    let forged = Arp {
        asks: true,
        from: (FORGER, ours),
        to: ours,
    };
    for _ in 0..200 {
        world.comes(arp::write(&forged, ALL_CARDS).to_vec());
        world.on(100);
    }
    assert_eq!((world.address(), world.claims), (Some(ours), 2));
    // It is defended once. The second time the filter lets nobody say it, and
    // then it is shown anew, which never ends as long as the other one speaks.
    assert_eq!((world.arps.len() - before, world.kept), (3, 1));
}

#[test]
fn a_flood_of_questions_gets_few_answers() {
    let mut world = honest(3600);
    world.on(5_000);
    let (ours, before) = (world.address().unwrap(), world.arps.len());
    let asks = Arp {
        asks: true,
        from: (FORGER, [10, 0, 2, 9]),
        to: ours,
    };
    for _ in 0..1000 {
        world.comes(arp::write(&asks, ALL_CARDS).to_vec());
        world.on(10);
    }
    assert!((27..=33).contains(&(world.arps.len() - before)));
}

#[test]
fn a_lease_ends_in_time_when_nobody_answers() {
    for lasts in [60, 100, 3600] {
        let mut world = honest(lasts);
        world.on(5_000);
        let (_, until) = world.network.unwrap();
        let before = world.dhcps.len();
        world.servers[0].is_up = false;
        world.until(until - 1);
        assert!(world.network.is_some());
        let asked = world.dhcps.len() - before;
        assert!((2..=12).contains(&asked), "{lasts}: {asked}");
        world.until(until);
        assert_eq!((world.network, world.lost), (None, 1));
        // And later there is one again.
        world.on(600_000);
        world.servers[0].is_up = true;
        world.on(70_000);
        assert!(world.network.is_some());
        world.is_quiet();
    }
}

#[test]
fn another_server_goes_on_with_what_the_first_gave() {
    let mut world = honest(600);
    world.on(5_000);
    let mut second = world.servers[0].clone();
    world.servers[0].is_up = false;
    second.address = [10, 0, 2, 3];
    world.servers.push(second);
    // At half only the first is asked; the second would answer anybody.
    world.until(524_000);
    assert_eq!(world.network.unwrap().0.server, [10, 0, 2, 1]);
    world.until(526_000);
    assert_eq!(world.network.unwrap().0.server, [10, 0, 2, 3]);
    assert_eq!(world.lost, 0);
}

#[test]
fn a_server_that_takes_it_back_is_believed() {
    let mut world = honest(600);
    world.on(5_000);
    let server = &mut world.servers[0];
    (server.next, server.ours) = (99, BTreeMap::new());
    world.until(299_000);
    assert_eq!(world.address(), Some([10, 0, 2, 20]));
    world.until(305_000);
    assert_eq!((world.address(), world.lost), (Some([10, 0, 2, 99]), 1));
}

#[test]
fn another_instance_goes_on_with_the_same() {
    let mut world = honest(600);
    world.on(5_000);
    for began in 2..50 {
        world.on(3_000);
        world.again(began);
    }
    world.on(700_000);
    assert_eq!((world.address(), world.lost), (Some([10, 0, 2, 20]), 0));
    // It was ours all the while, and each one shows it to the filter, as it
    // can't know whether that saw it.
    assert_eq!(world.probed[&[10, 0, 2, 20]].len(), 3 * 49);
    assert_eq!(world.kept, 0);
}

#[test]
fn another_instance_keeps_to_the_old_time() {
    let mut world = honest(600);
    world.on(5_000);
    world.servers[0].is_up = false;
    world.again(2);
    // Nobody says that we may, and it knows nobody that it knew before.
    world.on(4_100);
    assert_eq!((world.network, world.lost), (None, 1));
}

#[test]
fn a_cable_that_comes_back_to_the_same_network_changes_nothing() {
    for is_up in [true, false] {
        let mut world = honest(600);
        world.on(5_000);
        world.cable(false);
        world.on(100_000);
        assert!(world.network.is_some());
        world.servers[0].is_up = is_up;
        world.cable(true);
        world.on(60_000);
        assert_eq!(
            (world.address(), world.lost),
            (Some([10, 0, 2, 20]), 0),
            "{is_up}"
        );
        // Out for too long.
        world.cable(false);
        world.on(1_000_000);
        assert_eq!((world.network, world.lost), (None, 1));
    }
}

#[test]
fn a_cable_in_another_network_begins_anew() {
    for says_no in [true, false] {
        let mut world = honest(600);
        world.on(5_000);
        world.cable(false);
        let other = Server::new(3, 600);
        world.hosts = BTreeMap::from([(other.address, other.card)]);
        world.servers = vec![other];
        world.servers[0].is_up = says_no;
        world.cable(true);
        world.on(if says_no { 10 } else { 4_100 });
        assert_eq!((world.network, world.lost), (None, 1), "{says_no}");
        world.servers[0].is_up = true;
        world.on(20_000);
        assert_eq!(world.address(), Some([10, 0, 3, 20]));
        assert!(world.known.contains_key(&[10, 0, 3, 1]));
    }
}

#[test]
fn who_cant_be_around_here_is_nobody_at_once() {
    let mut world = honest(600);
    world.known.insert([9; 4], THEM);
    world.cell.wants(0, [9; 4]);
    world.settles();
    world.on(5_000);
    let before = world.arps.len();
    for address in [
        [10, 0, 3, 1],
        [10, 0, 2, 0],
        [10, 0, 2, 255],
        [10, 0, 2, 20],
        [9; 4],
    ] {
        world.known.insert(address, THEM);
        world.cell.wants(world.now, address);
        world.settles();
        assert!(!world.known.contains_key(&address), "{address:?}");
    }
    assert_eq!(world.arps.len(), before);
    world.hosts.insert([10, 0, 2, 7], FORGER);
    world.cell.wants(world.now, [10, 0, 2, 7]);
    world.on(10);
    assert_eq!(world.known.get(&[10, 0, 2, 7]), Some(&FORGER));
}

/// Everything at once. What must always hold is checked at each step above.
#[test]
fn in_a_bad_network_nothing_is_done_that_may_not_be() {
    let (mut had, mut lost, mut claims) = (0, 0, 0);
    for seed in 1..=400 {
        let lasts = [60, 61, 90, 300, 3600][seed as usize % 5];
        let mut world = World::new(seed, vec![Server::new(2, lasts), Server::new(1, lasts)]);
        for n in 3..12 {
            world.hosts.insert([10, 0, 2, n], [2, 0, 0, 0, 2, n]);
        }
        world.hosts.insert([10, 0, 2, 20], [2, 0, 0, 0, 2, 20]);
        (world.loses, world.late) = (world.random.below(60), 1 + world.random.below(1500));
        world.lies = seed % 2 == 0;
        world.cable(true);
        for _ in 0..400 {
            let wait = world.random.below(20_000);
            world.on(wait);
            match world.random.below(20) {
                0 => world.cable(!world.is_in),
                1 => {
                    let at = world.random.below(2) as usize;
                    world.servers[at].is_up = !world.servers[at].is_up;
                }
                2 => {
                    let began = world.now + 1000;
                    world.again(began);
                }
                3 if world.lies => {
                    let number = world.numbers.last().copied().unwrap_or(0);
                    world.lie(number, [10, 0, 2, 1]);
                }
                _ => {
                    let address = [10, 0, 2, world.random.below(30) as u8];
                    world.cell.wants(world.now, address);
                    world.settles();
                }
            }
            had += u32::from(world.network.is_some());
        }
        world.is_quiet();
        (lost, claims) = (lost + world.lost, claims + world.claims);
        // And then all is as it should be.
        (world.loses, world.late, world.lies) = (0, 5, false);
        world.servers.iter_mut().for_each(|one| one.is_up = true);
        world.cable(true);
        world.on(2 * 3_600_000 + 100_000);
        let (grant, _) = world.network.unwrap();
        let server = world.servers.iter().find(|one| one.address == grant.server);
        let server = server.unwrap();
        assert_eq!(
            world.known.get(&server.address),
            Some(&server.card),
            "{seed}"
        );
    }
    // It was neither too easy nor too hard.
    assert!(
        had > 40_000 && lost > 400 && claims > 400,
        "{had} {lost} {claims}"
    );
}

#[test]
fn another_instance_knows_at_once_where_it_is() {
    let mut world = honest(600);
    world.on(5_000);
    world.hosts.insert([10, 0, 2, 7], FORGER);
    world.servers[0].is_up = false;
    world.again(2);
    world.cell.wants(world.now, [10, 0, 2, 7]);
    world.on(10);
    assert_eq!(world.known.get(&[10, 0, 2, 7]), Some(&FORGER));
    assert!(world.known.contains_key(&[10, 0, 2, 1]));
}

#[test]
fn another_router_is_looked_for_when_a_server_names_one() {
    let mut world = honest(600);
    world.on(5_000);
    let (number, ours) = (world.cell.number(), world.address().unwrap());
    assert_eq!(world.known.len(), 1);
    // The server was given other settings; all else is as it was.
    world.servers[0].is_up = false;
    world.on(300_000);
    assert_ne!(world.cell.number(), number);
    let mut reply = Reply::new(5, world.cell.number(), ours, [10, 0, 2, 1], 600);
    reply.options.retain(|(kind, _)| *kind != 3);
    reply.options.push((3, vec![10, 0, 2, 9]));
    world.servers[0].ours.insert(ours, u64::MAX);
    world.hosts.insert([10, 0, 2, 9], FORGER);
    world.comes(reply.frame());
    world.on(1_000);
    assert_eq!(world.known, BTreeMap::from([([10, 0, 2, 9], FORGER)]));
}

#[test]
fn a_cable_that_is_still_in_changes_nothing() {
    let mut world = honest(600);
    world.on(5_000);
    let before = (world.arps.len(), world.dhcps.len());
    world.cable(true);
    world.on(5_000);
    assert_eq!((world.arps.len(), world.dhcps.len()), before);
}

#[test]
fn another_filter_is_told_what_is_known() {
    let mut world = honest(600);
    world.on(4_500);
    let before = (world.network, world.arps.len(), world.dhcps.len());
    (world.network, world.known) = (None, BTreeMap::new());
    // It is allowed here to say it without having asked just now.
    world.asked.insert([10, 0, 2, 1], world.now);
    world.cell.says();
    // Nobody wants anybody of a filter that has no network yet.
    world.settles();
    world.cell.wants(world.now, [10, 0, 2, 1]);
    world.settles();
    assert_eq!((world.network, world.arps.len(), world.dhcps.len()), before);
    assert_eq!(world.known.get(&[10, 0, 2, 1]), Some(&[2, 0, 0, 0, 2, 1]));
    world.network = None;
    world.cell.another_filter(world.now);
    world.settles();
    assert_eq!(world.network, before.0);
    // Without an address there is nothing to say.
    world.cell = Uplink::new(US, SECRET, 9);
    world.cell.says();
    assert_eq!(world.cell.step(world.now), None);
}

/// Another filter than the one that saw who has our address.
fn with_another_filter(world: &mut World) {
    world.known = BTreeMap::new();
    world.proof = Proof::new(SECOND);
    world.cell.another_filter(world.now);
    world.settles();
}

#[test]
fn another_filter_sees_that_our_address_is_ours() {
    let mut world = honest(600);
    world.on(5_000);
    assert_eq!(world.kept, 0);
    let ours = world.address().unwrap();
    with_another_filter(&mut world);
    // Whom a lane wants is found all the same, which is known here.
    world.asked.insert([10, 0, 2, 1], world.now);
    world.cell.wants(world.now, [10, 0, 2, 1]);
    world.on(900);
    assert!(world.known.contains_key(&[10, 0, 2, 1]));
    world.on(3_100);
    assert_eq!(world.kept, 0);
    assert!(world.proof.may(world.now, ours));
    // And who asks in the meantime is answered as soon as it has.
    with_another_filter(&mut world);
    let asks = Arp {
        asks: true,
        from: (FORGER, [10, 0, 2, 77]),
        to: ours,
    };
    world.comes(arp::write(&asks, ALL_CARDS).to_vec());
    world.on(1_000);
    assert_eq!(world.kept, 1);
    world.on(3_000);
    world.comes(arp::write(&asks, ALL_CARDS).to_vec());
    world.on(1_000);
    assert_eq!(world.kept, 1);
}

#[test]
fn who_has_our_address_too_keeps_us_silent_while_it_is_there() {
    let mut world = honest(600);
    world.on(5_000);
    let ours = world.address().unwrap();
    world.hosts.insert(ours, FORGER);
    with_another_filter(&mut world);
    world.on(60_000);
    assert!(!world.proof.may(world.now, ours));
    // Three questions, and then ten seconds.
    assert!(world.arps.len() < 40, "{}", world.arps.len());
    world.hosts.remove(&ours);
    world.on(20_000);
    assert!(world.proof.may(world.now, ours));
}
