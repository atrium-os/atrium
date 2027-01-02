#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]

extern crate std;

use crate::sockets::{
    Closed, No, Sockets, Tables, ALL_CLOSED, ALL_PORTS, ALL_SOCKETS, MOST_PORTS, MOST_SOCKETS,
    WAITS,
};
use crate::MOST_APPS;
use columen_filter::address::Address;
use columen_filter::packet::Kind;
use columen_rt::secret::Secret;
use std::boxed::Box;
use std::collections::{BTreeMap, BTreeSet};
use std::vec;
use std::vec::Vec;

const SECRET: Secret = Secret([5, 7]);

fn leak<T: Clone, const N: usize>(one: T) -> &'static mut [T; N] {
    let all: Box<[T]> = vec![one; N].into_boxed_slice();
    Box::leak(all).try_into().ok().unwrap()
}

pub(crate) fn sockets(began: u64, blocks: u64) -> Sockets {
    let tables = Tables {
        ports: leak::<_, ALL_PORTS>(0),
        sockets: leak::<_, ALL_SOCKETS>(None),
        closed: leak::<_, ALL_CLOSED>(Closed::NONE),
    };
    let mut sockets = Sockets::new(tables, SECRET, began);
    sockets.moves(blocks);
    sockets
}

/// Twenty-one of the 63, as one of three lanes has.
const BLOCKS: u64 = 0x2492_4924_9249_2492;

#[test]
fn an_app_has_so_many_and_no_more() {
    let mut all = sockets(1, BLOCKS);
    assert_eq!(BLOCKS.count_ones(), 21);
    let mut ports = BTreeSet::new();
    let mut numbers = vec![];
    for _ in 0..MOST_SOCKETS {
        let (number, port) = all.open(3, Kind::Udp, None, 0).unwrap();
        assert!(BLOCKS >> (port >> 10) & 1 == 1 && ports.insert(port));
        numbers.push(number);
    }
    assert_eq!(all.open(3, Kind::Udp, None, 0), Err(No::Full));
    // Another one has its own.
    assert!(all.open(4, Kind::Udp, None, 0).is_ok());
    assert_eq!(all.open(MOST_APPS, Kind::Udp, None, 0), Err(No::Full));
    // Each that is closed makes place, until too many ports wait.
    let mut closed = 0;
    let no = loop {
        assert!(all.close(3, numbers.pop().unwrap(), 1));
        closed += 1;
        match all.open(3, Kind::Udp, None, 1) {
            Ok((number, port)) => {
                assert!(ports.insert(port), "{port} so soon");
                numbers.push(number);
            }
            Err(no) => break no,
        }
    };
    assert_eq!((no, closed), (No::Later, MOST_PORTS - MOST_SOCKETS + 1));
    assert_eq!(all.open(3, Kind::Udp, None, WAITS), Err(No::Later));
    assert!(all.open(3, Kind::Udp, None, 1 + WAITS).is_ok());
}

#[test]
fn few_blocks_are_shared_out_as_well() {
    // Two blocks are 2048 ports: 32 for each of 32 apps.
    let mut all = sockets(1, 0b110);
    for app in 0..MOST_APPS {
        for _ in 0..32 {
            assert!(all.open(app, Kind::Udp, None, 0).is_ok());
        }
        assert_eq!(all.open(app, Kind::Udp, None, 0), Err(No::Later));
    }
    // And without a network there is none.
    all.moves(0);
    assert_eq!(all.open(0, Kind::Udp, None, 0), Err(No::Later));
}

#[test]
fn a_number_is_never_another_ones() {
    let mut all = sockets(1, BLOCKS);
    let (first, port) = all.open(0, Kind::Udp, None, 0).unwrap();
    let (theirs, other) = all.open(1, Kind::Echo, None, 0).unwrap();
    // Each counts its own, and learns nothing of the others.
    assert_eq!(first, theirs);
    assert_eq!(all.of(0, first).unwrap().port, Some(port));
    assert_eq!(all.of(1, first).unwrap().port, Some(other));
    assert!(all.of(2, first).is_none() && !all.close(2, first, 0));
    assert!(all.close(0, first, 0) && !all.close(0, first, 0));
    let (second, _) = all.open(0, Kind::Udp, None, 0).unwrap();
    assert_ne!(first, second);
    assert!(all.of(0, first).is_none());
    assert!(all.of(0, second).is_some());
}

#[test]
fn another_network_takes_all_ports_and_no_socket() {
    let only = Some((Address::four([1, 2, 3, 4]), 53));
    let mut all = sockets(1, BLOCKS);
    let (number, port) = all.open(0, Kind::Udp, only, 0).unwrap();
    let (gone, _) = all.open(0, Kind::Udp, None, 0).unwrap();
    all.close(0, gone, 0);
    all.moves(BLOCKS << 1);
    assert!(all.at(port).is_none());
    let socket = *all.of(0, number).unwrap();
    assert_eq!((socket.port, socket.only), (None, only));
    // It has its place still, and then no port waits for it.
    assert!(all.close(0, number, 0));
    for _ in 0..MOST_PORTS {
        let (number, port) = all.open(0, Kind::Udp, None, 0).unwrap();
        assert!(BLOCKS << 1 >> (port >> 10) & 1 == 1);
        all.close(0, number, 0);
    }
    assert_eq!(all.open(0, Kind::Udp, None, 0), Err(No::Later));
}

#[test]
fn another_instance_draws_other_ports() {
    let drawn = |began| -> Vec<u16> {
        let mut all = sockets(began, BLOCKS);
        let all = (0..50).map(|_| all.open(0, Kind::Udp, None, 0).unwrap().1);
        all.collect()
    };
    assert_eq!(drawn(1), drawn(1));
    let (one, other) = (drawn(1), drawn(2));
    let same = one.iter().filter(|port| other.contains(port)).count();
    assert!(same < 5, "{same}");
}

/// Random apps against the plainest account of it all.
#[test]
fn no_port_is_ever_two_ones() {
    let mut state = 1u64;
    let mut random = move |below: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % below
    };
    for blocks in [BLOCKS, 0b1110, 1 << 63] {
        let mut all = sockets(9, blocks);
        let most = (blocks.count_ones() as usize * 1024 / 64).min(MOST_PORTS);
        let mut now = 0;
        // By port: who has it, by which number, or until when it waits.
        let mut ports: BTreeMap<u16, (usize, Result<u64, u32>)> = BTreeMap::new();
        let mut full = [0; 2];
        for _ in 0..60_000 {
            now += u32::from(random(20) == 0) * random(3) as u32;
            ports.retain(|_, (_, how)| how.is_ok() || how.is_err_and(|until| now < until));
            let app = random(4) as usize * 9;
            let mine = |ports: &BTreeMap<u16, (usize, Result<u64, u32>)>| -> Vec<(u16, u64)> {
                let mine = ports.iter().filter(|(_, (whose, _))| *whose == app);
                mine.filter_map(|(port, (_, how))| Some((*port, how.ok()?)))
                    .collect()
            };
            match random(200) {
                0 => {
                    all.ends(app, now);
                    for (port, _) in mine(&ports) {
                        ports.insert(port, (app, Err(now + WAITS)));
                    }
                }
                1..=110 => {
                    let has = ports.values().filter(|(whose, _)| *whose == app).count();
                    let open = mine(&ports).len();
                    match all.open(app, Kind::Udp, None, now) {
                        Ok((number, port)) => {
                            assert!(open < MOST_SOCKETS && has < most);
                            assert_eq!(ports.insert(port, (app, Ok(number))), None);
                        }
                        Err(No::Full) => {
                            full[0] += 1;
                            assert_eq!(open, MOST_SOCKETS);
                        }
                        Err(No::Later) => {
                            full[1] += 1;
                            assert!(has >= most);
                        }
                    }
                }
                _ => {
                    let mine = mine(&ports);
                    if let Some((port, number)) =
                        mine.get(random(mine.len().max(1) as u64) as usize)
                    {
                        assert!(all.close(app, *number, now));
                        ports.insert(*port, (app, Err(now + WAITS)));
                    }
                }
            }
            let port = random(1 << 16) as u16;
            let known = ports.keys().nth(random(300) as usize).copied();
            for port in [port, known.unwrap_or(port)] {
                let is = all.at(port).map(|(app, socket)| (app, socket.number));
                let was = ports
                    .get(&port)
                    .and_then(|(app, how)| Some((*app, how.ok()?)));
                assert_eq!(is, was, "{port}");
            }
        }
        assert!(full[1] > 100, "{full:?}");
    }
}
