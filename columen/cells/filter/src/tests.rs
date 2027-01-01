#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]

extern crate std;

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::vec;
use std::vec::Vec;

use crate::address::{Address, Prefix};
use crate::flows::{Flow, Flows, Key, Times, FLOWS, PLACES};
use crate::judge::{Comes, Goes, Own, Remote, Rule, Way, World};
use crate::packet::{Kind, Turn, Why, HEADS};
use crate::ports::{Ports, BLOCKS, MOST_SINGLE};
use crate::secret::Secret;
use crate::MOST_LANES;

/// Numbers by chance, the same ones each time.
pub(crate) struct Chance(pub(crate) u64);

impl Chance {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 16
    }

    pub(crate) fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    pub(crate) fn one<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len())]
    }
}

pub(crate) fn at(text: &str) -> IpAddr {
    text.parse().unwrap()
}

pub(crate) fn address(of: IpAddr) -> Address {
    match of {
        IpAddr::V4(a) => Address::four(a.octets()),
        IpAddr::V6(a) => Address::six(a.octets()),
    }
}

fn prefix(text: &str) -> Prefix {
    let (first, bits) = text.split_once('/').unwrap();
    Prefix::of(address(at(first)), bits.parse().unwrap()).unwrap()
}

pub(crate) const SECRET: Secret = Secret([7, 9]);
const TCP: u8 = 6;
const UDP: u8 = 17;
pub(crate) const SYN: u8 = 2;
pub(crate) const ACK: u8 = 16;

/// What the sum of the header lacks.
fn lacks(head: &[u8]) -> u16 {
    let mut sum = 0u32;
    for two in head.chunks(2) {
        sum += u32::from(two[0]) << 8 | u32::from(two[1]);
    }
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// A packet with this in it.
fn ip(from: IpAddr, to: IpAddr, next: u8, what: &[u8]) -> Vec<u8> {
    let mut all = match (from, to) {
        (IpAddr::V4(from), IpAddr::V4(to)) => {
            let long = (20 + what.len()) as u16;
            let mut head = vec![0x45, 0, 0, 0, 1, 2, 0x40, 0, 64, next, 0, 0];
            head[2..4].copy_from_slice(&long.to_be_bytes());
            head.extend(from.octets());
            head.extend(to.octets());
            let sum = lacks(&head);
            head[10..12].copy_from_slice(&sum.to_be_bytes());
            head
        }
        (IpAddr::V6(from), IpAddr::V6(to)) => {
            let mut head = vec![0x60, 0, 0, 0, 0, 0, next, 64];
            head[4..6].copy_from_slice(&(what.len() as u16).to_be_bytes());
            head.extend(from.octets());
            head.extend(to.octets());
            head
        }
        _ => panic!("one of each"),
    };
    all.extend(what);
    all
}

fn two(a: u16, b: u16) -> Vec<u8> {
    [a.to_be_bytes(), b.to_be_bytes()].concat()
}

pub(crate) fn tcp(from: (&str, u16), to: (&str, u16), flags: u8) -> Vec<u8> {
    let mut what = two(from.1, to.1);
    what.extend([0, 0, 0, 1, 0, 0, 0, 2, 0x50, flags, 1, 0, 0, 0, 0, 0]);
    ip(at(from.0), at(to.0), TCP, &what)
}

pub(crate) fn udp(from: (&str, u16), to: (&str, u16)) -> Vec<u8> {
    let mut what = two(from.1, to.1);
    what.extend([0, 12, 0, 0, 1, 2, 3, 4]);
    ip(at(from.0), at(to.0), UDP, &what)
}

/// ICMP of either kind. After its first two bytes come the rest.
pub(crate) fn icmp(from: &str, to: &str, what: (u8, u8), rest: [u8; 4], more: &[u8]) -> Vec<u8> {
    let next = if at(from).is_ipv4() { 1 } else { 58 };
    let mut all = vec![what.0, what.1, 0, 0];
    all.extend(rest);
    all.extend(more);
    ip(at(from), at(to), next, &all)
}

pub(crate) fn echo(from: &str, to: &str, what: u8, number: u16) -> Vec<u8> {
    let [a, b] = number.to_be_bytes();
    icmp(from, to, (what, 0), [a, b, 0, 1], &[])
}

pub(crate) const FOUR: &str = "192.168.7.20";
pub(crate) const SIX: [&str; 2] = ["2001:db8:7::a", "2001:db8:7::b"];
const LINK: [&str; 2] = ["fe80::a", "fe80::b"];
pub(crate) const FAR: &str = "93.184.215.14";
pub(crate) const FAR_SIX: &str = "2606:2800:21f::1";

const fn rule(way: Way, kind: Kind, remote: Remote, ports: (u16, u16)) -> Option<Rule> {
    Some(Rule {
        way,
        kind,
        remote,
        ports,
    })
}

const ALL: (u16, u16) = (0, u16::MAX);

/// Two lanes. The first has the internet and a server, the second less.
pub(crate) fn world() -> World {
    let mut world = World::NONE;
    let own = |address_: &str, near: &str, lane| {
        Some(Own {
            address: address(at(address_)),
            near: prefix(near),
            lane,
        })
    };
    world.own[0] = own(FOUR, "192.168.7.0/24", None);
    for lane in 0..2u8 {
        let n = usize::from(lane);
        world.own[1 + n] = own(SIX[n], "2001:db8:7::/64", Some(lane));
        world.own[3 + n] = own(LINK[n], "fe80::/64", Some(lane));
    }
    let mut single = [None; MOST_SINGLE];
    single[0] = Some((443, 0));
    single[1] = Some((123, 1));
    let mut parts = [0; MOST_LANES];
    (parts[0], parts[1]) = (1, 1);
    world.ports = Ports::drawn(&SECRET, [1, 2, 3, 4], parts, single);
    let server = Way::In { own: (443, 443) };
    world.rules[0][0] = rule(Way::Out, Kind::Tcp, Remote::Internet, ALL);
    world.rules[0][1] = rule(Way::Out, Kind::Udp, Remote::Internet, (53, 443));
    // An echo has no port there, whatever the rule says.
    world.rules[0][2] = rule(Way::Out, Kind::Echo, Remote::Internet, (5, 6));
    world.rules[0][5] = rule(server, Kind::Tcp, Remote::Around, ALL);
    world.rules[0][6] = rule(server, Kind::Udp, Remote::Around, (1000, 50000));
    let printer = Remote::Within(prefix("192.168.7.9/32"));
    world.rules[1][0] = rule(Way::Out, Kind::Tcp, printer, (631, 631));
    world.rules[1][31] = rule(Way::Out, Kind::Udp, Remote::Around, ALL);
    world
}

/// A port of this lane.
pub(crate) fn port(world: &World, lane: u8) -> u16 {
    let first = world.ports.blocks_of(lane).trailing_zeros() as u16;
    first * 1024 + 77
}

fn out(world: &World, lane: u8, packet: &[u8]) -> Result<Goes, Why> {
    world.out(lane, &packet[..packet.len().min(HEADS)], packet.len())
}

fn back(world: &World, packet: &[u8]) -> Result<(u8, Comes), Why> {
    let all = world.back(&packet[..packet.len().min(HEADS)], packet.len());
    all.map(|(lane, how, _)| (lane, how))
}

/// A header of IPv4 with a changed byte, and its sum right again.
pub(crate) fn with(mut packet: Vec<u8>, at: usize, is: u8) -> Vec<u8> {
    packet[at] = is;
    packet[10..12].fill(0);
    let sum = lacks(&packet[..20]);
    packet[10..12].copy_from_slice(&sum.to_be_bytes());
    packet
}

// --- The second judgement, written from the lists of the design alone. ---

#[derive(PartialEq, Eq, Debug, Clone, Copy)]
struct Seen {
    kind: Kind,
    from: IpAddr,
    to: IpAddr,
    from_port: u16,
    to_port: u16,
    begins: bool,
    ends: bool,
    answers: bool,
}

#[derive(PartialEq, Eq, Debug, Clone, Copy)]
enum What {
    Carries(Seen),
    Tells(IpAddr, IpAddr, Seen),
}

fn word(p: &[u8], at: usize) -> Option<u16> {
    Some(u16::from(*p.get(at)?) << 8 | u16::from(*p.get(at + 1)?))
}

/// What is in it, if it is whole.
fn second_read(p: &[u8], whole: bool) -> Option<(What, usize)> {
    let four = match p.first()? >> 4 {
        4 => true,
        6 => false,
        _ => return None,
    };
    let (from, to, next, says, start): (IpAddr, IpAddr, u8, usize, usize);
    if four {
        let head = p.get(..20)?;
        start = 20;
        says = usize::from(word(p, 2)?);
        let fragment = (word(p, 6)? & !0x4000) != 0;
        if head[0] != 0x45 || fragment || says < 20 {
            return None;
        }
        if whole && lacks(head) != 0 {
            return None;
        }
        next = head[9];
        from = Ipv4Addr::new(head[12], head[13], head[14], head[15]).into();
        to = Ipv4Addr::new(head[16], head[17], head[18], head[19]).into();
    } else {
        let head = p.get(..40)?;
        start = 40;
        says = 40 + usize::from(word(p, 4)?);
        next = head[6];
        let a: [u8; 16] = head[8..24].try_into().ok()?;
        let b: [u8; 16] = head[24..40].try_into().ok()?;
        let (a, b) = (Ipv6Addr::from(a), Ipv6Addr::from(b));
        if a.to_ipv4_mapped().is_some() || b.to_ipv4_mapped().is_some() {
            return None;
        }
        (from, to) = (a.into(), b.into());
    }
    if whole && says > p.len() {
        return None;
    }
    let inside = p.get(start..if whole { says } else { p.len() })?;
    if inside.len() < 8 {
        return None;
    }
    let mut seen = Seen {
        kind: Kind::Echo,
        from,
        to,
        from_port: word(inside, 0)?,
        to_port: word(inside, 2)?,
        begins: false,
        ends: false,
        answers: false,
    };
    match (next, four) {
        (TCP, _) => {
            seen.kind = Kind::Tcp;
            if whole {
                let words = inside.get(12)? >> 4;
                if inside.len() < 20 || words < 5 || usize::from(words) * 4 > inside.len() {
                    return None;
                }
                let flags = inside[13];
                seen.begins = flags & SYN > 0 && flags & ACK == 0;
                seen.ends = flags & 5 > 0;
            }
        }
        (UDP, _) => {
            seen.kind = Kind::Udp;
            let uplinks = if four { 67..=68 } else { 546..=547 };
            let is = uplinks.contains(&seen.from_port) || uplinks.contains(&seen.to_port);
            if whole && (is || usize::from(word(inside, 4)?) != inside.len()) {
                return None;
            }
        }
        (1, true) | (58, false) => {
            let asks = inside[0] == if four { 8 } else { 128 };
            let answers = inside[0] == if four { 0 } else { 129 };
            let number = word(inside, 4)?;
            if asks && (!whole || inside[1] == 0) {
                (seen.from_port, seen.to_port) = (number, 0);
            } else if whole && answers && inside[1] == 0 {
                (seen.from_port, seen.to_port) = (0, number);
                seen.answers = true;
            } else if whole {
                let errors: &[u8] = if four { &[3, 11] } else { &[1, 2, 3] };
                if !errors.contains(&inside[0]) {
                    return None;
                }
                let end = says.min(HEADS);
                let (of, _) = second_read(p.get(start + 8..end)?, false)?;
                let What::Carries(of) = of else {
                    return None;
                };
                if of.from.is_ipv4() != four {
                    return None;
                }
                return Some((What::Tells(from, to, of), says));
            } else {
                return None;
            }
        }
        _ => return None,
    }
    Some((What::Carries(seen), says))
}

/// The IPv4 address in one of IPv6, or the address.
fn hidden(a: IpAddr) -> Option<Ipv4Addr> {
    let IpAddr::V6(a) = a else {
        return None;
    };
    let s = a.segments();
    let of = |high: u16, low: u16| Ipv4Addr::from(u32::from(high) << 16 | u32::from(low));
    match s {
        [0x64, 0xff9b, 0, 0, 0, 0, high, low] => Some(of(high, low)),
        [0x2002, high, low, ..] => Some(of(high, low)),
        _ => None,
    }
}

/// Nobody can be there, or we are.
fn second_nobody(a: IpAddr) -> bool {
    if let Some(inner) = hidden(a) {
        if second_nobody(inner.into()) {
            return true;
        }
    }
    let ours: Vec<IpAddr> = [FOUR, SIX[0], SIX[1], LINK[0], LINK[1]].map(at).into();
    if ours.contains(&a) {
        return true;
    }
    match a {
        IpAddr::V4(a) => {
            let [first, ..] = a.octets();
            let ends = [
                Ipv4Addr::new(192, 168, 7, 0),
                Ipv4Addr::new(192, 168, 7, 255),
            ];
            first == 0 || a.is_loopback() || a.is_multicast() || first >= 240 || ends.contains(&a)
        }
        IpAddr::V6(a) => a.is_multicast() || a.segments()[..6] == [0; 6],
    }
}

fn second_around(a: IpAddr) -> bool {
    match a {
        IpAddr::V4(a) => {
            let [x, y, ..] = a.octets();
            a.is_private() || a.is_link_local() || x == 100 && (64..128).contains(&y)
        }
        IpAddr::V6(six) => {
            let s = six.segments();
            s[0] & 0xfe00 == 0xfc00
                || s[0] & 0xffc0 == 0xfe80
                || s[..4] == [0x2001, 0xdb8, 7, 0]
                || s[..3] == [0x64, 0xff9b, 1]
                || hidden(a).is_some_and(|inner| second_around(inner.into()))
        }
    }
}

fn second_owner(world: &World, a: IpAddr, port: u16) -> Option<u8> {
    match a {
        a if a == at(FOUR) && port == 443 => Some(0),
        a if a == at(FOUR) && port == 123 => Some(1),
        a if a == at(FOUR) => {
            (0..2).find(|lane| world.ports.blocks_of(*lane) >> (port / 1024) & 1 == 1)
        }
        a if a == at(SIX[0]) || a == at(LINK[0]) => Some(0),
        a if a == at(SIX[1]) || a == at(LINK[1]) => Some(1),
        _ => None,
    }
}

/// Whether [`world`] lets the lane begin that.
fn second_asks(lane: u8, s: &Seen) -> bool {
    let around = second_around(s.to);
    match (lane, s.kind) {
        (0, Kind::Tcp | Kind::Echo) => !around,
        (0, Kind::Udp) => !around && (53..=443).contains(&s.to_port),
        (1, Kind::Tcp) => s.to == at("192.168.7.9") && s.to_port == 631,
        (1, Kind::Udp) => around,
        _ => false,
    }
}

/// Whether somebody there may use the lane's server.
fn second_serves(lane: u8, kind: Kind, own: u16, there: IpAddr, port: u16) -> bool {
    let may = kind == Kind::Tcp || kind == Kind::Udp && (1000..=50000).contains(&port);
    lane == 0 && own == 443 && may && second_around(there)
}

/// Nothing is allowed, or: whether it makes a flow.
pub(crate) fn second_out(world: &World, lane: u8, p: &[u8]) -> Option<bool> {
    let (What::Carries(s), says) = second_read(p, true)? else {
        return None;
    };
    if says != p.len() || s.answers || second_nobody(s.to) {
        return None;
    }
    if second_owner(world, s.from, s.from_port) != Some(lane) {
        return None;
    }
    if !s.begins && second_serves(lane, s.kind, s.from_port, s.to, s.to_port) {
        return Some(false);
    }
    second_asks(lane, &s).then_some(true)
}

/// For whom it is, and whether that needs a flow, and how long it is.
fn second_back(world: &World, p: &[u8]) -> Option<(u8, bool, usize)> {
    let (what, says) = second_read(p, true)?;
    let (who, to, port, kind, there, far) = match what {
        What::Carries(s) if s.kind == Kind::Echo && !s.answers => return None,
        What::Carries(s) => (s.from, s.to, s.to_port, s.kind, s.from, s.from_port),
        What::Tells(from, to, s) if s.from == to => {
            (from, to, s.from_port, s.kind, s.to, s.to_port)
        }
        What::Tells(..) => return None,
    };
    if second_nobody(who) {
        return None;
    }
    let lane = second_owner(world, to, port)?;
    Some((lane, !second_serves(lane, kind, port, there, far), says))
}

/// One that is mostly right.
pub(crate) fn by_chance(world: &World, chance: &mut Chance) -> Vec<u8> {
    let four = chance.below(5) < 3;
    let ours: &[&str] = if four {
        &[FOUR]
    } else {
        &[SIX[0], SIX[1], LINK[0], LINK[1]]
    };
    let theirs: &[&str] = if four {
        &[
            FAR,
            FAR,
            FAR,
            "192.168.7.9",
            "192.168.7.9",
            "10.1.2.3",
            "172.31.0.1",
            "172.32.0.1",
            "169.254.1.1",
            "100.64.0.1",
            "100.128.0.1",
            "0.1.2.3",
            "127.0.0.1",
            "224.0.0.251",
            "239.1.1.1",
            "240.0.0.1",
            "255.255.255.255",
            "192.168.7.255",
            "192.168.7.0",
            FOUR,
            "192.168.8.1",
            "1.1.1.1",
        ]
    } else {
        &[
            FAR_SIX,
            FAR_SIX,
            FAR_SIX,
            "2001:db8:7::99",
            "2001:db8:8::1",
            "fd00::1",
            "fe80::99",
            "::",
            "::1",
            "::1.2.3.4",
            "::ffff:1.2.3.4",
            "ff02::fb",
            "64:ff9b::5db8:d70e",
            "64:ff9b::a01:203",
            "64:ff9b::7f00:1",
            "64:ff9b::c0a8:714",
            "64:ff9b:1::1",
            "2002:c0a8:0709::1",
            "2002:5db8:d70e::1",
            "2002:e000:1::1",
            SIX[0],
            LINK[1],
        ]
    };
    let ours_ports = [port(world, 0), port(world, 0), port(world, 1), 443, 123, 80];
    let (us, them) = (chance.one(ours), chance.one(theirs));
    let (ours, theirs) = (
        chance.one(&ours_ports),
        chance.one(&[443, 53, 631, 40000, 67, 546, 52, 444, 999, 50001]),
    );
    let flags = chance.one(&[SYN, ACK, SYN | ACK, 4, 17]);
    let is_out = chance.below(2) == 0;
    let (from, to) = if is_out {
        ((us, ours), (them, theirs))
    } else {
        ((them, theirs), (us, ours))
    };
    let some: [u8; 2] = if four { [8, 0] } else { [128, 129] };
    let quoted = match chance.below(3) {
        0 => tcp((us, ours), (them, theirs), ACK),
        1 => udp((us, ours), (them, theirs)),
        _ => echo(us, them, some[0], ours),
    };
    let errors: &[u8] = if four {
        &[3, 11, 5, 12]
    } else {
        &[1, 2, 3, 4, 134, 143]
    };
    let teller = if four { "192.168.7.1" } else { FAR_SIX };
    match chance.below(4) {
        0 => tcp(from, to, flags),
        1 => udp(from, to),
        2 => echo(from.0, to.0, chance.one(&some), ours),
        _ => icmp(teller, us, (chance.one(errors), 1), [0; 4], &quoted),
    }
}

/// Two judgements that were written apart come to the same.
#[test]
fn two_judgements_agree() {
    let world = world();
    let mut chance = Chance(41);
    // How often each answer was given.
    let mut seen = [0u32; 7];
    for n in 0..600_000u32 {
        let mut packet = by_chance(&world, &mut chance);
        let four = packet[0] >> 4 == 4;
        match n % 6 {
            // One or two bytes are others, and mostly the sum is right.
            0 | 1 => {
                for _ in 0..=chance.below(2) {
                    let at = chance.below(packet.len());
                    let bit = 1 << chance.below(8);
                    packet[at] = chance.one(&[packet[at] ^ bit, chance.0 as u8, 0, 0xff]);
                }
                if four && chance.below(4) > 0 {
                    packet = with(packet.clone(), 8, 9);
                }
            }
            // It ends early, or has more behind it.
            2 => packet.truncate(chance.below(packet.len() + 1)),
            3 => packet.resize(packet.len() + chance.below(70), 0xa5),
            _ => {}
        }
        for lane in 0..3 {
            let first = match out(&world, lane, &packet) {
                Ok(Goes::Asks(..)) => Some(true),
                Ok(Goes::Serves) => Some(false),
                Err(_) => None,
            };
            let second = second_out(&world, lane, &packet);
            assert_eq!(first, second, "out, lane {lane}: {packet:02x?}");
            seen[match first {
                Some(true) => 0,
                Some(false) => 1,
                None => 2,
            }] += 1;
        }
        let head = &packet[..packet.len().min(HEADS)];
        let first = world.back(head, packet.len()).ok();
        let second = second_back(&world, &packet);
        let same = first.map(|(lane, how, says)| (lane, how != Comes::Served, says));
        assert_eq!(same, second, "back: {packet:02x?}");
        seen[match first {
            Some((_, Comes::If(..), _)) => 3,
            Some((_, Comes::Served, _)) => 4,
            Some((_, Comes::Tells(_), _)) => 5,
            None => 6,
        }] += 1;
    }
    assert!(seen.iter().all(|n| *n > 1000), "{seen:?}");
}

/// Of any bytes, and of any length, something is said and nothing breaks.
#[test]
fn any_bytes_are_judged() {
    let world = world();
    let mut chance = Chance(5);
    for n in 0..200_000usize {
        let length = n % (HEADS + 1);
        let mut packet: Vec<u8> = (0..length).map(|_| chance.next() as u8).collect();
        if let (Some(first), true) = (packet.first_mut(), n % 3 > 0) {
            *first = chance.one(&[0x45, 0x60]);
        }
        let second = second_out(&world, 0, &packet).is_some();
        assert_eq!(out(&world, 0, &packet).is_ok(), second);
        // It may say that it is longer than what there is a copy of.
        let _ = world.out(0, &packet, 1500);
        let _ = world.back(&packet, 1500);
        let _ = world.back(&packet, 3);
    }
}

/// Each length of a good one but its own is refused.
#[test]
fn only_a_whole_packet_goes_out() {
    let world = world();
    let port = port(&world, 0);
    let good = [
        tcp((FOUR, port), (FAR, 443), SYN),
        udp((FOUR, port), (FAR, 443)),
        echo(FOUR, FAR, 8, port),
        tcp((SIX[0], 5), (FAR_SIX, 443), SYN),
        udp((SIX[0], 5), (FAR_SIX, 443)),
        echo(SIX[0], FAR_SIX, 128, 5),
    ];
    for packet in good {
        assert!(matches!(out(&world, 0, &packet), Ok(Goes::Asks(..))));
        let mut more = packet.clone();
        more.resize(HEADS, 0);
        for length in 0..=HEADS {
            let all = world.out(0, &more[..length], length);
            assert_eq!(all.is_ok(), length == packet.len());
            let first = world.out(0, &more[..length], packet.len());
            assert_eq!(first.is_ok(), length >= packet.len());
        }
    }
}

/// What no rule can allow is refused for that reason, whatever the rules.
#[test]
fn what_no_rule_can_allow() {
    let mut world = world();
    let port = port(&world, 0);
    let everybody = [prefix("0.0.0.0/0"), prefix("::/0")].map(Remote::Within);
    for (n, kind) in [Kind::Tcp, Kind::Udp, Kind::Echo].into_iter().enumerate() {
        for (m, all) in everybody.into_iter().enumerate() {
            world.rules[0][n * 2 + m] = rule(Way::Out, kind, all, ALL);
            let server = Way::In { own: ALL };
            world.rules[0][10 + n * 2 + m] = rule(server, kind, all, ALL);
        }
    }
    let us = (FOUR, port);
    let good = || udp(us, (FAR, 53));
    let says = |packet: Vec<u8>, why: Why| {
        assert_eq!(out(&world, 0, &packet), Err(why), "{packet:02x?}");
    };
    assert!(out(&world, 0, &good()).is_ok());
    says(with(good(), 0, 0x55), Why::Broken);
    says(with(good(), 0, 0x44), Why::Broken);
    says(with(good(), 0, 0x46), Why::Options);
    says(with(good(), 3, 31), Why::Broken);
    says(with(good(), 3, 33), Why::Broken);
    says(with(good(), 6, 0x20), Why::Fragment);
    says(with(good(), 6, 0x80), Why::Fragment);
    says(with(good(), 7, 1), Why::Fragment);
    says(with(good(), 9, 2), Why::Kind);
    says(with(good(), 9, 50), Why::Kind);
    says(with(good(), 9, 58), Why::Kind);
    let mut bad = good();
    bad[10] ^= 1;
    says(bad, Why::Broken);
    let mut bad = good();
    bad[25] = 11;
    says(bad, Why::Broken);
    let mut bad = tcp(us, (FAR, 1), ACK);
    bad[32] = 0x40;
    says(bad.clone(), Why::Broken);
    bad[32] = 0x60;
    says(bad, Why::Broken);

    for next in [0, 43, 44, 50, 51, 60, 1, 59, 135] {
        let mut packet = udp((SIX[0], 1), (FAR_SIX, 53));
        packet[6] = next;
        let why = match next {
            44 => Why::Fragment,
            1 | 59 | 135 => Why::Kind,
            _ => Why::Options,
        };
        says(packet, why);
    }

    for from in [FAR, "192.168.7.21", "0.0.0.0", "127.0.0.1"] {
        says(udp((from, port), (FAR, 53)), Why::Source);
    }
    for from in [SIX[1], LINK[1], FAR_SIX, "::", "::1", "::ffff:192.168.7.20"] {
        says(udp((from, port), (FAR_SIX, 53)), Why::Source);
    }
    // The other one's ICMP is none.
    let mut packet = echo(SIX[0], FAR_SIX, 128, 1);
    packet[6] = 1;
    says(packet, Why::Kind);
    says(with(echo(FOUR, FAR, 8, port), 9, 58), Why::Kind);
    let other = self::port(&world, 1);
    for own in [other, 123, 80, 0] {
        says(udp((FOUR, own), (FAR, 53)), Why::Port);
        says(tcp((FOUR, own), (FAR, 53), SYN), Why::Port);
        says(echo(FOUR, FAR, 8, own), Why::Port);
    }

    let places = [
        FOUR,
        "0.0.0.0",
        "0.9.9.9",
        "127.0.0.1",
        "127.255.0.1",
        "224.0.0.1",
        "239.255.255.250",
        "240.0.0.1",
        "255.255.255.255",
        "192.168.7.255",
        "192.168.7.0",
    ];
    for to in places {
        says(udp(us, (to, 53)), Why::Place);
        let IpAddr::V4(four) = at(to) else {
            panic!("of IPv4");
        };
        let [a, b, c, d] = four.octets();
        let (high, low) = (
            u16::from(a) << 8 | u16::from(b),
            u16::from(c) << 8 | u16::from(d),
        );
        let inside = std::format!("64:ff9b::{high:x}:{low:x}");
        says(udp((SIX[0], 1), (&inside, 53)), Why::Place);
        let inside = std::format!("2002:{high:x}:{low:x}::1");
        says(udp((SIX[0], 1), (&inside, 53)), Why::Place);
    }
    for to in [
        SIX[0],
        SIX[1],
        LINK[1],
        "::",
        "::1",
        "::ffff:1.2.3.4",
        "::1.2.3.4",
        "ff02::1",
    ] {
        says(udp((SIX[0], 1), (to, 53)), Why::Place);
    }

    says(udp(us, (FAR, 67)), Why::Uplinks);
    says(udp(us, (FAR, 68)), Why::Uplinks);
    says(udp((SIX[0], 1), (FAR_SIX, 546)), Why::Uplinks);
    says(udp((SIX[0], 1), (FAR_SIX, 547)), Why::Uplinks);
    for what in [130, 131, 132, 133, 134, 135, 136, 137, 143] {
        let packet = icmp(SIX[0], FAR_SIX, (what, 0), [0; 4], &[0; 16]);
        says(packet, Why::Uplinks);
    }
    // To be asked by others, to redirect, and to tell of errors.
    for what in [0, 3, 5, 9, 10, 11, 12, 13] {
        let quoted = udp((FAR, 1), (FOUR, port));
        says(icmp(FOUR, FAR, (what, 0), [0; 4], &quoted), Why::Kind);
    }
    says(echo(SIX[0], FAR_SIX, 129, 1), Why::Kind);
    // No other answer than the one that there is.
    says(icmp(FOUR, FAR, (8, 1), [0; 4], &[]), Why::Kind);
}

/// What comes in is refused for its reason, though a rule allows all.
#[test]
fn what_never_comes_in() {
    let mut world = world();
    let port = port(&world, 0);
    let server = Way::In { own: ALL };
    for (n, all) in ["0.0.0.0/0", "::/0"].into_iter().enumerate() {
        let all = Remote::Within(prefix(all));
        world.rules[0][n] = rule(server, Kind::Udp, all, ALL);
        world.rules[0][n + 2] = rule(server, Kind::Echo, all, ALL);
    }
    let says = |packet: Vec<u8>, why: Why| {
        assert_eq!(back(&world, &packet), Err(why), "{packet:02x?}");
    };
    let us = (FOUR, port);
    let good = || udp((FAR, 9), us);
    assert_eq!(back(&world, &good()), Ok((0, Comes::Served)));
    let sources = [
        FOUR,
        "0.0.0.0",
        "127.0.0.1",
        "224.0.0.1",
        "255.255.255.255",
        "192.168.7.255",
        "250.0.0.1",
    ];
    for from in sources {
        says(udp((from, 9), us), Why::Source);
        let quoted = udp(us, (FAR, 9));
        says(icmp(from, FOUR, (3, 4), [0; 4], &quoted), Why::Source);
    }
    for from in [
        SIX[0],
        SIX[1],
        LINK[0],
        "::",
        "::1",
        "ff02::1",
        "::ffff:1.2.3.4",
    ] {
        says(udp((from, 9), (SIX[0], 7)), Why::Source);
    }
    for to in [
        "192.168.7.21",
        "192.168.7.255",
        "224.0.0.251",
        "255.255.255.255",
    ] {
        says(udp((FAR, 9), (to, port)), Why::Place);
    }
    says(udp((FAR_SIX, 9), ("2001:db8:7::c", 7)), Why::Place);
    says(udp((FAR, 9), (FOUR, 80)), Why::Unasked);
    says(with(good(), 0, 0x46), Why::Options);
    says(with(good(), 7, 9), Why::Fragment);
    says(udp((FAR, 67), us), Why::Uplinks);
    says(echo(FAR, FOUR, 8, port), Why::Kind);
    says(echo(FAR_SIX, SIX[0], 128, 1), Why::Kind);
    // Nobody can begin with an answer.
    let answer = back(&world, &echo(FAR, FOUR, 0, port));
    assert!(matches!(answer, Ok((0, Comes::If(..)))));
    // A redirection, and news of a router.
    let quoted = udp(us, (FAR, 9));
    says(icmp(FAR, FOUR, (5, 0), [0; 4], &quoted), Why::Kind);
    says(
        icmp(FAR_SIX, SIX[0], (134, 0), [0; 4], &[0; 8]),
        Why::Uplinks,
    );
    // An error that quotes what we can't have sent.
    let stranger = udp((FAR, 9), (FOUR, port));
    says(icmp(FAR, FOUR, (3, 4), [0; 4], &stranger), Why::Unasked);
    // Of one that is filled up the lane gets what the packet says.
    let mut short = good();
    let length = short.len();
    short.resize(46, 0xee);
    let all = world.back(&short, short.len());
    assert_eq!(all, Ok((0, Comes::Served, length)));
}

/// The rules only allow, and each part of one counts.
#[test]
fn each_part_of_a_rule_counts() {
    let world = world();
    let (one, two) = (port(&world, 0), port(&world, 1));
    let may = |lane: u8, packet: &[u8]| match out(&world, lane, packet) {
        Ok(_) => true,
        Err(Why::NoRule) => false,
        Err(why) => panic!("{why:?}: {packet:02x?}"),
    };
    // The internet is everything but what is around here.
    assert!(may(0, &tcp((FOUR, one), (FAR, 22), SYN)));
    let around = [
        "192.168.7.1",
        "192.168.9.1",
        "10.0.0.1",
        "172.16.0.1",
        "172.31.9.9",
        "169.254.7.7",
        "100.64.0.1",
        "100.127.0.1",
    ];
    for to in around {
        assert!(!may(0, &tcp((FOUR, one), (to, 80), SYN)), "{to}");
        assert!(may(1, &udp((FOUR, two), (to, 80))), "{to}");
    }
    for to in [
        "172.15.0.1",
        "172.32.0.1",
        "100.63.0.1",
        "100.128.0.1",
        "192.169.0.1",
    ] {
        assert!(may(0, &tcp((FOUR, one), (to, 80), SYN)), "{to}");
        assert!(!may(1, &udp((FOUR, two), (to, 80))), "{to}");
    }
    let around = [
        "2001:db8:7::1",
        "fd12::1",
        "fc00::1",
        "fe80::1",
        "febf::1",
        "64:ff9b::c0a8:909",
        "64:ff9b::a00:1",
        "2002:a00:1::1",
        "64:ff9b:1::1",
    ];
    for to in around {
        assert!(!may(0, &tcp((SIX[0], 1), (to, 80), SYN)), "{to}");
        assert!(may(1, &udp((SIX[1], 1), (to, 80))), "{to}");
    }
    for to in [
        "2001:db8:8::1",
        "fec0::1",
        "64:ff9b::101:101",
        "2002:101:101::1",
    ] {
        assert!(may(0, &tcp((SIX[0], 1), (to, 80), SYN)), "{to}");
        assert!(!may(1, &udp((SIX[1], 1), (to, 80))), "{to}");
    }
    // Ports, kinds, and that one lane's rule is no other's.
    for (port, is) in [(52, false), (53, true), (443, true), (444, false)] {
        assert_eq!(may(0, &udp((FOUR, one), (FAR, port))), is);
    }
    let printer = "192.168.7.9";
    assert!(may(1, &tcp((FOUR, two), (printer, 631), SYN)));
    assert!(!may(1, &tcp((FOUR, two), (printer, 632), SYN)));
    assert!(!may(1, &tcp((FOUR, two), ("192.168.7.8", 631), SYN)));
    assert!(!may(1, &echo(FOUR, printer, 8, two)));
    assert!(may(0, &echo(FOUR, FAR, 8, one)));
}

/// What is reached without the router is around here, though its addresses
/// are of the whole internet.
#[test]
fn a_network_of_public_addresses_is_around_here() {
    let mut world = world();
    world.own[0] = Some(Own {
        address: address(at("198.51.100.5")),
        near: prefix("198.51.100.0/25"),
        lane: None,
    });
    let asks = |to: &str| {
        let packet = tcp((SIX[0], 1), (to, 80), SYN);
        out(&world, 0, &packet).map(|_| ())
    };
    let own = ("198.51.100.5", port(&world, 0));
    for (to, is) in [("198.51.100.9", false), ("198.51.100.129", true)] {
        let packet = tcp(own, (to, 80), SYN);
        assert_eq!(out(&world, 0, &packet).is_ok(), is);
    }
    assert_eq!(asks("64:ff9b::c633:6409"), Err(Why::NoRule));
    assert_eq!(asks("2002:c633:6409::1"), Err(Why::NoRule));
    assert_eq!(asks("64:ff9b::c633:6405"), Err(Why::Place));
    assert_eq!(asks("64:ff9b::c633:647f"), Err(Why::Place));
    assert_eq!(asks("64:ff9b::c633:6481"), Ok(()));
}

/// What TCP says of its beginning and its end is read as it is.
#[test]
fn a_connection_begins_and_ends() {
    let world = world();
    let own = port(&world, 0);
    for flags in 0..=255u8 {
        let begins = flags & (SYN | ACK) == SYN;
        let ends = flags & 1 != 0 || flags & 4 != 0;
        let turn = Turn { begins, ends };
        let key = key(Kind::Tcp, own);
        let packet = tcp((FOUR, own), (FAR, 443), flags);
        assert_eq!(out(&world, 0, &packet), Ok(Goes::Asks(key, turn)));
        let packet = tcp((FAR, 443), (FOUR, own), flags);
        assert_eq!(back(&world, &packet), Ok((0, Comes::If(key, turn))));
    }
}

/// A server answers from its port, to whom the rule names, and can't begin.
#[test]
fn a_server_answers_and_does_not_begin() {
    let world = world();
    let us = (FOUR, 443);
    let friend = ("192.168.7.50", 5000);
    assert_eq!(back(&world, &tcp(friend, us, SYN)), Ok((0, Comes::Served)));
    assert_eq!(
        out(&world, 0, &tcp(us, friend, SYN | ACK)),
        Ok(Goes::Serves)
    );
    assert_eq!(out(&world, 0, &tcp(us, friend, ACK)), Ok(Goes::Serves));
    assert_eq!(out(&world, 0, &tcp(us, friend, SYN)), Err(Why::NoRule));
    assert_eq!(out(&world, 1, &tcp(us, friend, ACK)), Err(Why::Port));
    // From another port, or to somebody else.
    let other = (FOUR, port(&world, 0));
    assert_eq!(out(&world, 0, &tcp(other, friend, ACK)), Err(Why::NoRule));
    let far = tcp((FAR, 5000), us, SYN);
    assert!(matches!(back(&world, &far), Ok((0, Comes::If(..)))));
    for (port, is) in [(999, false), (1000, true), (50000, true), (50001, false)] {
        let packet = udp((friend.0, port), us);
        assert_eq!(back(&world, &packet) == Ok((0, Comes::Served)), is);
    }
    // It hears that its packets are too long, though nothing is remembered.
    let quoted = tcp(us, friend, ACK);
    let error = icmp("192.168.7.1", FOUR, (3, 4), [0; 4], &quoted);
    assert_eq!(back(&world, &error), Ok((0, Comes::Served)));
    // Who may also ask there fills no flows by answering.
    let mut both = world;
    both.rules[0][9] = rule(Way::Out, Kind::Tcp, Remote::Around, ALL);
    assert_eq!(out(&both, 0, &tcp(us, friend, ACK)), Ok(Goes::Serves));
    assert!(matches!(
        out(&both, 0, &tcp(us, friend, SYN)),
        Ok(Goes::Asks(..))
    ));
}

/// An error belongs to whoever sent what it quotes.
#[test]
fn an_error_is_told_to_who_sent_it() {
    let world = world();
    for lane in 0..2u8 {
        let own = port(&world, lane);
        let n = usize::from(lane);
        let all = [
            (
                FOUR,
                FAR,
                (3, 4),
                tcp((FOUR, own), (FAR, 9), ACK),
                Kind::Tcp,
            ),
            (FOUR, FAR, (11, 0), udp((FOUR, own), (FAR, 9)), Kind::Udp),
            (FOUR, FAR, (3, 1), echo(FOUR, FAR, 8, own), Kind::Echo),
            (
                SIX[n],
                FAR_SIX,
                (2, 0),
                tcp((SIX[n], own), (FAR_SIX, 9), ACK),
                Kind::Tcp,
            ),
            (
                SIX[n],
                FAR_SIX,
                (1, 4),
                udp((SIX[n], own), (FAR_SIX, 9)),
                Kind::Udp,
            ),
            (
                SIX[n],
                FAR_SIX,
                (3, 0),
                echo(SIX[n], FAR_SIX, 128, own),
                Kind::Echo,
            ),
        ];
        for (us, them, what, mut quoted, kind) in all {
            // Somebody on the way counted the hops and not the sum.
            if quoted[0] == 0x45 {
                quoted[8] = 1;
            }
            let key = Key {
                remote: address(at(them)),
                remote_port: if kind == Kind::Echo { 0 } else { 9 },
                own_port: own,
                kind,
            };
            let start = if quoted[0] == 0x45 { 20 } else { 40 };
            for length in 0..=quoted.len() {
                let error = icmp(them, us, what, [0; 4], &quoted[..length]);
                let is = back(&world, &error);
                if length < start + 8 {
                    assert_eq!(is, Err(Why::Broken));
                } else {
                    assert_eq!(is, Ok((lane, Comes::Tells(key))));
                }
            }
        }
    }
}

// --- Ports. ---

/// Each port has one owner, and each lane has its part of them.
#[test]
fn the_ports_are_given_out_by_parts() {
    let given = [
        [1, 1, 1, 0, 0, 0, 0, 0],
        [4, 2, 1, 0, 0, 0, 0, 3],
        [1; 8],
        [255; 8],
    ];
    for parts in given {
        let ports = Ports::drawn(&SECRET, [0; 4], parts, [None; MOST_SINGLE]);
        let sum: u32 = parts.iter().map(|p| u32::from(*p)).sum();
        let mut all = 0u64;
        for (lane, part) in (0u8..).zip(parts) {
            let blocks = ports.blocks_of(lane);
            assert_eq!(blocks & all, 0);
            all |= blocks;
            let (has, wants) = (blocks.count_ones() * sum, u32::from(part) * 63);
            assert!(has.abs_diff(wants) < sum, "{parts:?} {lane}: {has} {wants}");
        }
        assert_eq!(all, !1);
        for port in 0..=u16::MAX {
            let whose = ports.owner(port);
            assert_eq!(whose.is_none(), port < 1024);
            let lane = whose.map(|lane| ports.blocks_of(lane) >> (port / 1024) & 1);
            assert_ne!(lane, Some(0));
        }
    }
    let none = Ports::drawn(&SECRET, [0; 4], [0; 8], [None; MOST_SINGLE]);
    assert_eq!(none, Ports::NONE);
}

/// One that is given alone is of that lane, whoever has the block.
#[test]
fn a_single_port_goes_before_its_block() {
    let world = world();
    let (one, two) = (port(&world, 0), port(&world, 1));
    let mut single = [None; MOST_SINGLE];
    single[3] = Some((one, 1));
    single[15] = Some((22, 0));
    let mut parts = [0; MOST_LANES];
    (parts[0], parts[1]) = (1, 1);
    let ports = Ports::drawn(&SECRET, [1, 2, 3, 4], parts, single);
    assert_eq!(ports.owner(one), Some(1));
    assert_eq!(ports.owner(one + 1), Some(0));
    assert_eq!(ports.owner(two), Some(1));
    assert_eq!(ports.owner(22), Some(0));
    assert_eq!(ports.owner(23), None);
    assert_eq!(ports.single_of(1).collect::<Vec<_>>(), [one]);
}

/// The same secret and network give the same blocks, and another of either
/// gives others, of which each is as likely.
#[test]
fn whose_a_block_is_is_drawn() {
    let parts = [1, 1, 1, 0, 0, 0, 0, 0];
    let drawn = |secret: u64, network: u64| {
        let secret = Secret([secret, 3]);
        Ports::drawn(&secret, [network, 0, 0, 0], parts, [None; MOST_SINGLE])
    };
    assert_eq!(drawn(1, 1), drawn(1, 1));
    let mut seen = BTreeSet::new();
    let mut first = [0u32; BLOCKS];
    for n in 0..3000u64 {
        let ports = if n % 2 == 0 { drawn(n, 1) } else { drawn(1, n) };
        let blocks = ports.blocks_of(0);
        assert!(seen.insert(blocks) || n == 1, "{n}");
        for (block, count) in first.iter_mut().enumerate() {
            *count += u32::from(blocks >> block & 1 == 1);
        }
    }
    // A third of 3000, and five times how much chance makes of it.
    assert_eq!(first[0], 0);
    assert!(
        first[1..].iter().all(|n| n.abs_diff(1000) < 130),
        "{first:?}"
    );
}

/// The first and the third of the values that its authors give.
#[test]
fn the_hash_is_siphash() {
    let key = Secret([0x0706_0504_0302_0100, 0x0f0e_0d0c_0b0a_0908]);
    assert_eq!(key.of(&[]), 0x726f_db47_dd0e_0e31);
    assert_eq!(key.of(&[0x0706_0504_0302_0100]), 0x93f5_f579_9a93_2462);
}

// --- Flows. ---

const HZ: u64 = 1000;
const TIMES: Times = Times::new(HZ);
const OPEN: Turn = Turn {
    begins: true,
    ends: false,
};
const GOES: Turn = Turn {
    begins: false,
    ends: false,
};
const OVER: Turn = Turn {
    begins: false,
    ends: true,
};

fn key(kind: Kind, n: u16) -> Key {
    Key {
        remote: address(at(FAR)),
        remote_port: 443,
        own_port: n,
        kind,
    }
}

/// Until when one stands that nothing more comes for.
fn lasts(flows: &mut Flows, key: &Key, now: u64) -> u64 {
    let has = |flows: &mut Flows, s: u64| flows.has(&SECRET, key, now + s * HZ);
    let end = (0..9000).find(|s| !has(flows, *s)).unwrap();
    assert!((end..9000).all(|s| !has(flows, s)));
    end
}

#[test]
fn a_flow_lasts_as_long_as_is_written() {
    let mut rows = vec![None; FLOWS];
    let flows = &mut Flows::new(&mut rows, TIMES);
    let goes = GOES;
    for kind in [Kind::Udp, Kind::Echo] {
        let key = key(kind, 1);
        flows.went(&SECRET, key, goes, 0);
        assert_eq!(lasts(flows, &key, 0), 120);
        // A stranger can't keep it.
        assert!(flows.came(&SECRET, &key, goes, 100 * HZ));
        assert_eq!(lasts(flows, &key, 100 * HZ), 20);
        assert!(!flows.came(&SECRET, &key, goes, 120 * HZ));
    }
}

#[test]
fn a_connection_lasts_as_long_as_is_written() {
    let mut rows = vec![None; FLOWS];
    let flows = &mut Flows::new(&mut rows, TIMES);
    let (key, other) = (key(Kind::Tcp, 1), key(Kind::Udp, 1));
    assert!(!flows.came(&SECRET, &key, GOES, 0));
    flows.went(&SECRET, key, OPEN, 0);
    assert_eq!(lasts(flows, &key, 0), 30);
    assert!(!flows.came(&SECRET, &other, GOES, 0));
    // The first answer makes it a long one, and no other after it.
    assert!(flows.came(&SECRET, &key, GOES, 10 * HZ));
    assert_eq!(lasts(flows, &key, 0), 7450);
    assert!(flows.came(&SECRET, &key, GOES, 1000 * HZ));
    assert_eq!(lasts(flows, &key, 0), 7450);
    flows.went(&SECRET, key, GOES, 2000 * HZ);
    assert_eq!(lasts(flows, &key, 2000 * HZ), 7440);
    // That it is over may be anybody's word, and the next out undoes it.
    assert!(flows.came(&SECRET, &key, OVER, 3000 * HZ));
    assert_eq!(lasts(flows, &key, 3000 * HZ), 240);
    assert!(flows.came(&SECRET, &key, OVER, 3100 * HZ));
    assert_eq!(lasts(flows, &key, 3100 * HZ), 140);
    flows.went(&SECRET, key, GOES, 3200 * HZ);
    assert_eq!(lasts(flows, &key, 3200 * HZ), 7440);
    // Near its end it isn't made longer by that.
    assert!(flows.came(&SECRET, &key, OVER, (3200 + 7400) * HZ));
    assert_eq!(lasts(flows, &key, 3200 * HZ), 7440);
    // The lane's own word holds.
    flows.went(&SECRET, key, OVER, 4000 * HZ);
    flows.went(&SECRET, key, GOES, 4100 * HZ);
    assert!(flows.came(&SECRET, &key, GOES, 4200 * HZ));
    assert_eq!(lasts(flows, &key, 4100 * HZ), 240);
    // And then the same ports again.
    flows.went(&SECRET, key, OPEN, 4300 * HZ);
    assert_eq!(lasts(flows, &key, 4300 * HZ), 30);
    assert!(flows.came(&SECRET, &key, GOES, 4301 * HZ));
    assert_eq!(lasts(flows, &key, 4301 * HZ), 7440);
    flows.forget();
    assert!(!flows.came(&SECRET, &key, GOES, 4301 * HZ));
    // One that is seen in its middle, as after a start of this cell.
    flows.went(&SECRET, key, GOES, 0);
    assert_eq!(lasts(flows, &key, 0), 7440);
}

/// Each part of what a flow is known by counts.
#[test]
fn another_flow_is_another() {
    let mut rows = vec![None; FLOWS];
    let flows = &mut Flows::new(&mut rows, TIMES);
    let one = key(Kind::Udp, 1);
    flows.went(&SECRET, one, GOES, 0);
    let others = [
        Key { own_port: 2, ..one },
        Key {
            remote_port: 444,
            ..one
        },
        Key {
            kind: Kind::Tcp,
            ..one
        },
        Key {
            remote: address(at(FAR_SIX)),
            ..one
        },
        Key {
            remote: Address(one.remote.0 ^ 1 << 127),
            ..one
        },
    ];
    assert!(others.iter().all(|key| !flows.has(&SECRET, key, 1)));
    // Though they were all looked for in the same places.
    let mut rows = vec![None; PLACES];
    let flows = &mut Flows::new(&mut rows, TIMES);
    flows.went(&SECRET, one, GOES, 0);
    assert!(flows.has(&SECRET, &one, 1));
    assert!(others.iter().all(|key| !flows.has(&SECRET, key, 1)));
}

/// Who has to go when there is no room: one that is past, then one that is
/// over or was never answered, then the oldest.
#[test]
fn the_least_of_them_goes() {
    let mut rows = vec![None; PLACES];
    let flows = &mut Flows::new(&mut rows, TIMES);
    for n in 0..8u16 {
        let now = 1000 * HZ + u64::from(n ^ 5);
        let key = key(Kind::Tcp, n);
        flows.went(&SECRET, key, OPEN, now);
        if n != 3 {
            assert!(flows.came(&SECRET, &key, GOES, now));
        }
    }
    flows.went(&SECRET, key(Kind::Tcp, 6), OVER, 1000 * HZ);
    let now = 1001 * HZ;
    let mut there: Vec<u16> = (0..8).collect();
    // 6 is over, 3 was never answered a moment later, and then by age, which
    // is n ^ 5.
    for (new, goes) in (100u16..).zip([6, 3, 5, 4, 7, 1, 0, 2]) {
        flows.went(&SECRET, key(Kind::Tcp, new), OPEN, now);
        assert!(flows.came(&SECRET, &key(Kind::Tcp, new), GOES, now));
        there.retain(|n| *n != goes);
        there.push(new);
        let has = |n: &u16| flows.has(&SECRET, &key(Kind::Tcp, *n), now);
        let all: Vec<u16> = (0..8).chain(100..=new).filter(has).collect();
        assert_eq!(all, there);
        assert_eq!(flows.count(now), 8);
    }
    // One that is past goes before all, though it was a good one.
    let late = now + 7000 * HZ;
    for n in 101..108 {
        flows.went(&SECRET, key(Kind::Tcp, n), GOES, late);
    }
    flows.went(&SECRET, key(Kind::Tcp, 102), OVER, late);
    let now = now + 7440 * HZ - 1;
    flows.went(&SECRET, key(Kind::Tcp, 102), OVER, now);
    flows.went(&SECRET, key(Kind::Udp, 1), GOES, now + 1);
    assert!(flows.has(&SECRET, &key(Kind::Tcp, 102), now + 1));
    assert!(!flows.has(&SECRET, &key(Kind::Tcp, 100), now + 1));
}

/// Of those that are as good the one goes that was quiet for the longest,
/// though others are kept for less long.
#[test]
fn the_quiet_one_goes() {
    let mut rows = vec![None; PLACES];
    let flows = &mut Flows::new(&mut rows, TIMES);
    for n in 0..8 {
        let kind = [Kind::Udp, Kind::Tcp, Kind::Echo, Kind::Udp][usize::from(n % 4)];
        let now = 5000 * HZ + 60 * u64::from(n ^ 1) * HZ / 8;
        flows.went(&SECRET, key(kind, n), GOES, now);
        assert!(flows.came(&SECRET, &key(kind, n), GOES, now));
    }
    let now = 5060 * HZ;
    // The first of all, though it has nearly two hours to go.
    flows.went(&SECRET, key(Kind::Udp, 100), GOES, now);
    assert!(!flows.has(&SECRET, &key(Kind::Tcp, 1), now));
    assert_eq!(flows.count(now), 8);
    // And one that is over before one that is older.
    flows.went(&SECRET, key(Kind::Tcp, 5), OVER, now);
    assert!(flows.came(&SECRET, &key(Kind::Udp, 100), GOES, now));
    flows.went(&SECRET, key(Kind::Udp, 101), GOES, now);
    assert!(!flows.has(&SECRET, &key(Kind::Tcp, 5), now));
    assert!(flows.has(&SECRET, &key(Kind::Udp, 0), now));
}

/// Nearly all the room is used before one goes that is needed, and who
/// doesn't know the secret can't pick ones that meet.
#[test]
fn the_places_are_by_chance() {
    let mut rows = vec![None; FLOWS];
    let flows = &mut Flows::new(&mut rows, TIMES);
    for n in 0..1024 {
        flows.went(&SECRET, key(Kind::Udp, n), GOES, 0);
    }
    assert!(flows.count(0) >= 1015, "{}", flows.count(0));
    for n in 1024..20000 {
        flows.went(&SECRET, key(Kind::Udp, n), GOES, 0);
        assert!(flows.has(&SECRET, &key(Kind::Udp, n), 0));
    }
    assert!(flows.count(0) > 2040, "{}", flows.count(0));
}

/// Who knows no secret can't pick ones that meet: those that do with one
/// don't with another.
#[test]
fn what_meets_is_secret() {
    let (mut rows, mut fresh) = (vec![None; FLOWS], vec![None; FLOWS]);
    let first = key(Kind::Udp, 0);
    let mut meet = Vec::new();
    // Each that pushes the first one out of a table where eight more that
    // met it are.
    let flows = &mut Flows::new(&mut rows, TIMES);
    flows.went(&SECRET, first, GOES, 0);
    for n in 1..60000 {
        flows.went(&SECRET, key(Kind::Udp, n), GOES, 1);
        if !flows.has(&SECRET, &first, 2) {
            meet.push(n);
            flows.forget();
            flows.went(&SECRET, first, GOES, 0);
        }
    }
    assert!(meet.len() > 20, "{}", meet.len());
    let flows = &mut Flows::new(&mut fresh, TIMES);
    for n in &meet {
        flows.went(&Secret([8, 9]), key(Kind::Udp, *n), GOES, 0);
    }
    assert_eq!(flows.count(0), meet.len());
}

/// Against a plain list, with a clock that jumps.
#[test]
fn flows_are_as_a_plain_list_says() {
    #[derive(Clone, Copy)]
    struct Plain {
        answered: bool,
        over: bool,
        until: u64,
    }
    let mut rows = vec![None; FLOWS];
    let flows = &mut Flows::new(&mut rows, TIMES);
    // No more than the places, so none has to go.
    let keys: [Key; 8] =
        core::array::from_fn(|n| key([Kind::Tcp, Kind::Udp, Kind::Tcp][n % 3], n as u16));
    let mut list: [Option<Plain>; 8] = [None; 8];
    let mut chance = Chance(77);
    let mut now = 0u64;
    let mut stood = 0;
    for _ in 0..200_000 {
        let most = chance.one(&[1, 10, 31, 125, 245, 7445]);
        now += chance.next() % (most * HZ);
        let n = chance.below(8);
        let tcp = keys[n].kind == Kind::Tcp;
        let turn = if tcp {
            chance.one(&[OPEN, GOES, GOES, GOES, OVER])
        } else {
            GOES
        };
        let there = list[n].filter(|p| now < p.until);
        stood += usize::from(there.is_some());
        let time = |p: &Plain| {
            HZ * match (tcp, p.over, p.answered) {
                (false, ..) => 120,
                (_, true, _) => 240,
                (_, _, true) => 7440,
                _ => 30,
            }
        };
        if chance.below(2) == 0 {
            flows.went(&SECRET, keys[n], turn, now);
            let mut p = there.unwrap_or(Plain {
                answered: !turn.begins,
                over: false,
                until: 0,
            });
            if turn.begins {
                (p.answered, p.over) = (false, false);
            }
            p.over |= turn.ends;
            p.until = now + time(&p);
            list[n] = Some(p);
        } else {
            assert_eq!(flows.came(&SECRET, &keys[n], turn, now), there.is_some());
            list[n] = there.map(|mut p| {
                if tcp && !p.answered && !p.over {
                    p.answered = true;
                    p.until = now + time(&p);
                }
                if turn.ends {
                    p.until = p.until.min(now + 240 * HZ);
                }
                p
            });
        }
        for (key, p) in keys.iter().zip(&list) {
            let stands = p.is_some_and(|p| now < p.until);
            assert_eq!(flows.has(&SECRET, key, now), stands);
        }
    }
    assert!(stood > 50_000, "{stood}");
}

/// As many bytes as the design counts with.
#[test]
fn a_flow_has_32_bytes() {
    assert_eq!(size_of::<Option<Flow>>(), 32);
}
