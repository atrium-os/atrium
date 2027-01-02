//! Ours against `smoltcp`, which has nothing of it.

#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::cast_possible_truncation
)]

extern crate std;

use crate::connection::{Connection, Opens, Stands, Why};
use crate::segment::{Segment, MOST};
use crate::tests_parts::Chance;
use smoltcp::iface::{Config, Interface, SocketSet};
use smoltcp::phy::{Checksum, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::Instant;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr};
use std::collections::{BTreeMap, VecDeque};
use std::vec;
use std::vec::Vec;

const MS: u64 = 1000;
const SECOND: u64 = 1000 * MS;

#[derive(Default)]
struct Wire {
    to: VecDeque<Vec<u8>>,
    from: Vec<Vec<u8>>,
    longest: usize,
}

struct Comes(Vec<u8>);
struct Leaves<'a>(&'a mut Vec<Vec<u8>>);

impl RxToken for Comes {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl TxToken for Leaves<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, long: usize, f: F) -> R {
        let mut packet = vec![0; long];
        let result = f(&mut packet);
        self.0.push(packet);
        result
    }
}

impl Device for Wire {
    type RxToken<'a> = Comes;
    type TxToken<'a> = Leaves<'a>;

    fn receive(&mut self, _: Instant) -> Option<(Comes, Leaves<'_>)> {
        let packet = self.to.pop_front()?;
        Some((Comes(packet), Leaves(&mut self.from)))
    }

    fn transmit(&mut self, _: Instant) -> Option<Leaves<'_>> {
        Some(Leaves(&mut self.from))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut is = DeviceCapabilities::default();
        is.medium = Medium::Ip;
        is.max_transmission_unit = self.longest;
        // The sums are the cell's, and not looked at here.
        is.checksum.ipv4 = Checksum::None;
        is.checksum.tcp = Checksum::None;
        is
    }
}

/// An IPv4 head without a sum before it.
fn wrapped(tcp: &[u8]) -> Vec<u8> {
    let long = (20 + tcp.len()) as u16;
    let mut packet = vec![0x45, 0];
    packet.extend(long.to_be_bytes());
    packet.extend([0, 0, 0x40, 0, 64, 6, 0, 0, 10, 0, 0, 1, 10, 0, 0, 2]);
    packet.extend(tcp);
    packet
}

fn byte(who: u8, n: u64) -> u8 {
    (n.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 56) as u8 ^ who
}

/// How long it took until both had all.
fn talk(chance: &mut Chance, (loses, late): (u64, u64), all: (u64, u64), takes: u64) -> u64 {
    let rings = (
        1u32 << (13 + chance.below(5)),
        1u32 << (13 + chance.below(5)),
    );
    let longest = [576usize, 1280, 1500][chance.below(3) as usize];
    let opens = Opens {
        ports: (50_000, 443),
        first: chance.next() as u32,
        times: chance.next() as u32,
        rings,
        longest: (longest - 40) as u16,
    };
    let start = 1000 * SECOND;
    let mut now = start;
    let mut c = Connection::new(opens, now);
    let (mut out, mut into) = (vec![0u8; rings.0 as usize], vec![0u8; rings.1 as usize]);
    let mut wire = Wire {
        longest,
        ..Wire::default()
    };
    let at = |now: u64| Instant::from_micros(now as i64);
    let mut config = Config::new(HardwareAddress::Ip);
    config.random_seed = chance.next();
    let mut other = Interface::new(config, &mut wire, at(now));
    other.update_ip_addrs(|all| {
        all.push(IpCidr::new(IpAddress::v4(10, 0, 0, 2), 24))
            .unwrap();
    });
    let size = 1usize << (13 + chance.below(5));
    let buffer = || tcp::SocketBuffer::new(vec![0; size]);
    let mut socket = tcp::Socket::new(buffer(), buffer());
    socket.listen(443).unwrap();
    let mut sockets = SocketSet::new(vec![]);
    let handle = sockets.add(socket);
    let mut way: BTreeMap<(u64, u64), (bool, Vec<u8>)> = BTreeMap::new();
    let (mut count, mut wrote, mut read) = (0u64, 0u64, 0u64);
    let (mut others_wrote, mut others_read) = (0u64, 0u64);
    while now < start + 900 * SECOND {
        let mut goes = Vec::new();
        while let Some(one) = c.sends(now) {
            let mut head = [0; MOST];
            let long = one.segment.write(&mut head).unwrap();
            let mut tcp = head[..long].to_vec();
            let ring = out.len() as u64;
            tcp.extend((one.bytes.0..one.bytes.1).map(|n| out[(n % ring) as usize]));
            goes.push((true, wrapped(&tcp)));
        }
        let _ = other.poll(at(now), &mut wire, &mut sockets);
        goes.extend(wire.from.drain(..).map(|packet| (false, packet)));
        for one in goes {
            if chance.below(1000) >= loses {
                let more = if chance.below(1000) < late {
                    chance.below(takes)
                } else {
                    0
                };
                count += 1;
                way.insert((now + takes + more, count), one);
            }
        }
        // The apps.
        let has = c.has();
        let room = (has + out.len() as u64 - wrote).min(all.0 - wrote);
        for n in wrote..wrote + room {
            let ring = out.len() as u64;
            out[(n % ring) as usize] = byte(1, n);
        }
        wrote += room;
        assert!(c.writes(wrote, (wrote == all.0, false), now));
        for n in read..c.came() {
            assert_eq!(into[(n % into.len() as u64) as usize], byte(2, n));
        }
        read = c.came();
        assert!(c.reads(read));
        let socket = sockets.get_mut::<tcp::Socket>(handle);
        if socket.can_recv() {
            let bytes = socket.recv(|bytes| (bytes.len(), bytes.to_vec())).unwrap();
            for got in bytes {
                assert_eq!(got, byte(1, others_read));
                others_read += 1;
            }
        }
        if socket.can_send() {
            let bytes: Vec<u8> = (others_wrote..all.1)
                .take(5000)
                .map(|n| byte(2, n))
                .collect();
            others_wrote += socket.send_slice(&bytes).unwrap() as u64;
        }
        if others_wrote == all.1 && socket.may_send() {
            socket.close();
        }
        match c.stands() {
            Stands::Over(Why::Done) => {
                assert_eq!((others_read, read), all);
                return now - start;
            }
            Stands::Over(why) => assert_eq!(why, Why::Done),
            _ => {}
        }
        let theirs = other
            .poll_at(at(now), &sockets)
            .map(|at| at.total_micros() as u64);
        let next = way.first_key_value().map(|((when, _), _)| *when);
        // What the app wrote goes at once.
        let wrote_now = (room > 0).then_some(now);
        let then = [c.when(), theirs, next, wrote_now]
            .into_iter()
            .flatten()
            .min();
        let state = sockets.get::<tcp::Socket>(handle).state();
        assert!(
            then.is_some(),
            "nobody does anything: {state} {others_wrote} {others_read} {read} {all:?} {c:?}"
        );
        let then = then.unwrap();
        now = then.max(now + 10);
        while let Some(entry) = way.first_entry().filter(|e| e.key().0 <= now) {
            let (to_other, packet) = entry.remove();
            if to_other {
                wire.to.push_back(packet);
                continue;
            }
            let tcp = &packet[20..];
            let (segment, begin) = Segment::read(tcp).unwrap();
            let bytes = &tcp[begin..];
            if let Some(takes) = c.hears(&segment, bytes.len() as u64, now) {
                let ring = into.len() as u64;
                for (n, place) in (takes.bytes.0..takes.bytes.1).zip(takes.skip..) {
                    into[(n % ring) as usize] = bytes[place as usize];
                }
            }
        }
    }
    assert!(now < start, "it has no end: {c:?}");
    0
}

#[test]
fn somebody_elses_is_understood() {
    let mut chance = Chance(41);
    for n in 0..300 {
        let way = ([0, 10, 100][n % 3], [0, 100][n / 3 % 2]);
        let mut many = || {
            let bits = chance.below(18);
            chance.below(1 << bits)
        };
        let all = (many(), many());
        let takes = [100, 20 * MS][n / 6 % 2];
        let time = talk(&mut chance, way, all, takes);
        std::eprintln!("{way:?} {all:?} {takes}: {time}");
    }
}
