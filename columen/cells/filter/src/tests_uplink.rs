#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]

extern crate std;

use std::vec;
use std::vec::Vec;

use crate::address::Address;
use crate::calls::{
    cable, whole, Fact, AROUND, BEGIN, EXCHANGE, FACT, INTERNET, LANE, LOOK, MORE, NETWORK, TOLD,
};
use crate::frames::{self, Form};
use crate::pace::Pace;
use crate::packet::Why;
use crate::rounds::{Done, Place};
use crate::service::Answer;
use crate::tests::{udp, FAR, FOUR};
use crate::tests_rounds::{CARD, ROUTER};
use crate::tests_service::{badge, is, network, uplink, Rig, ENTRIES, EPOCH, TWO};
use crate::wants::{Wants, MOST_WANTS};
use columen_net::calls::give;
use columen_net::{Back, Give};

const OURS: [u8; 4] = [192, 168, 7, 20];
const OTHER: [u8; 6] = [2, 0, 0, 0, 0, 9];
const ALL: [u8; 6] = [0xff; 6];

/// What there is of an ARP frame that can be another.
#[derive(Clone, Copy)]
struct Arp {
    to: [u8; 6],
    from: [u8; 6],
    op: u8,
    sender: [u8; 6],
    address: [u8; 4],
    target: [u8; 6],
    whose: [u8; 4],
}

impl Arp {
    fn asks(address: [u8; 4]) -> Arp {
        let (to, from, sender, target) = (ALL, CARD, CARD, [0; 6]);
        Arp {
            to,
            from,
            op: 1,
            sender,
            address,
            target,
            whose: [192, 168, 7, 9],
        }
    }

    fn answers() -> Arp {
        Arp {
            to: OTHER,
            op: 2,
            target: OTHER,
            ..Arp::asks(OURS)
        }
    }

    fn frame(self) -> Vec<u8> {
        let head = [8, 6, 0, 1, 8, 0, 6, 4, 0, self.op];
        [
            &self.to[..],
            &self.from,
            &head,
            &self.sender,
            &self.address,
            &self.target,
            &self.whose,
        ]
        .concat()
    }
}

/// A question of a client, whole.
const DISCOVERS: [u8; 3] = [53, 1, 1];
const WANTS: [u8; 10] = [55, 8, 1, 3, 6, 26, 51, 54, 58, 59];
const ROOM: [u8; 4] = [57, 2, 5, 220];

/// The same with other options, behind the magic word.
fn with(options: &[&[u8]]) -> Vec<u8> {
    let mut frame = discover();
    let options = options.concat();
    frame[42 + 240..].fill(0);
    frame[42 + 240..][..options.len()].copy_from_slice(&options);
    frame
}

fn asks(to: [u8; 6], from: [u8; 4], there: [u8; 4], ports: (u16, u16)) -> Vec<u8> {
    let mut says = vec![0; 300];
    says[..8].copy_from_slice(&[1, 1, 6, 0, 1, 2, 3, 4]);
    says[12..16].copy_from_slice(&from);
    says[28..34].copy_from_slice(&CARD);
    let options = [&[99, 130, 83, 99][..], &DISCOVERS, &WANTS, &ROOM, &[255]].concat();
    says[236..236 + options.len()].copy_from_slice(&options);
    let text = |a: [u8; 4]| std::format!("{}", std::net::Ipv4Addr::from(a));
    // The header of a packet between others, as this can't read its ports.
    let mut packet = udp((&text([10, 0, 0, 1]), 1), (&text([10, 0, 0, 2]), 2));
    packet.truncate(28);
    packet[2..4].copy_from_slice(&328u16.to_be_bytes());
    packet[12..16].copy_from_slice(&from);
    packet[16..20].copy_from_slice(&there);
    packet[20..22].copy_from_slice(&ports.0.to_be_bytes());
    packet[22..24].copy_from_slice(&ports.1.to_be_bytes());
    packet[24..26].copy_from_slice(&308u16.to_be_bytes());
    summed(&mut packet);
    [&to[..], &CARD, &[8, 0], &packet, &says].concat()
}

/// Put the sum of its header right.
fn summed(packet: &mut [u8]) {
    packet[10..12].fill(0);
    let words = packet[..20].chunks(2);
    let all: u64 = words.map(|w| u64::from(w[0]) * 256 + u64::from(w[1])).sum();
    let sum = !(all % 0xffff) as u16;
    packet[10..12].copy_from_slice(&sum.to_be_bytes());
}

fn discover() -> Vec<u8> {
    asks(ALL, [0; 4], [255; 4], (68, 67))
}

fn out(frame: &[u8]) -> Result<Form, Why> {
    frames::out(frame, CARD, Some(is(FOUR)))
}

#[test]
fn what_an_honest_client_says_may_go() {
    let of_ours = [192, 168, 7, 20];
    assert_eq!(is(FOUR), Address::four(of_ours));
    for arp in [Arp::asks(OURS), Arp::answers()] {
        assert_eq!(out(&arp.frame()), Ok(Form::Arp));
    }
    let asked = Arp::asks([0; 4]);
    assert_eq!(out(&asked.frame()), Ok(Form::Asks(asked.whose)));
    // One that is known is asked directly.
    assert_eq!(
        out(&Arp {
            to: OTHER,
            ..Arp::asks(OURS)
        }
        .frame()),
        Ok(Form::Arp)
    );
    assert_eq!(out(&discover()), Ok(Form::Dhcp));
    for (to, there) in [(ALL, [255; 4]), (ROUTER, [192, 168, 7, 1])] {
        assert_eq!(out(&asks(to, OURS, there, (68, 67))), Ok(Form::Dhcp));
    }
    // While nothing is ours only nobody speaks.
    assert!(frames::out(&Arp::asks([0; 4]).frame(), CARD, None).is_ok());
    for frame in [Arp::asks(OURS).frame(), Arp::answers().frame()] {
        assert_eq!(frames::out(&frame, CARD, None), Err(Why::Source));
    }
    let unicast = asks(ROUTER, OURS, [192, 168, 7, 1], (68, 67));
    assert_eq!(frames::out(&unicast, CARD, None), Err(Why::Source));
}

#[test]
fn nobody_speaks_for_another_by_arp() {
    let (asks, answers) = (Arp::asks(OURS), Arp::answers());
    let router = [192, 168, 7, 1];
    for (bad, why) in [
        (
            Arp {
                address: router,
                ..asks
            },
            Why::Source,
        ),
        (
            Arp {
                address: router,
                ..answers
            },
            Why::Source,
        ),
        (
            Arp {
                from: OTHER,
                ..asks
            },
            Why::Source,
        ),
        (
            Arp {
                sender: OTHER,
                ..asks
            },
            Why::Source,
        ),
        (
            Arp {
                sender: OTHER,
                ..answers
            },
            Why::Source,
        ),
        // An answer to all would be believed by many.
        (
            Arp {
                to: ALL,
                target: ALL,
                ..answers
            },
            Why::Uplinks,
        ),
        (Arp { to: ALL, ..answers }, Why::Uplinks),
        (
            Arp {
                target: ROUTER,
                ..answers
            },
            Why::Uplinks,
        ),
        (
            Arp {
                address: [0; 4],
                ..answers
            },
            Why::Uplinks,
        ),
        (
            Arp {
                target: OTHER,
                ..asks
            },
            Why::Uplinks,
        ),
        (Arp { op: 3, ..asks }, Why::Uplinks),
        (Arp { op: 0, ..asks }, Why::Uplinks),
        (
            Arp {
                to: [1, 0, 0x5e, 0, 0, 1],
                ..asks
            },
            Why::Uplinks,
        ),
    ] {
        assert_eq!(out(&bad.frame()), Err(why));
    }
    let good = asks.frame();
    for long in 0..good.len() {
        assert!(out(&good[..long]).is_err(), "{long}");
    }
    assert_eq!(out(&[&good[..], &[0]].concat()), Err(Why::Uplinks));
    // Only whom it asks for, and which one host it asks, is its own matter.
    for bit in 0..good.len() * 8 {
        let mut bad = good.clone();
        bad[bit / 8] ^= 1 << (bit % 8);
        let may = bit >= 38 * 8 || bit == 0;
        assert_eq!(out(&bad).is_ok(), may, "{bit}");
    }
}

#[test]
fn nobody_speaks_for_another_by_dhcp() {
    let good = discover();
    for long in 0..good.len() {
        assert!(out(&good[..long]).is_err(), "{long}");
    }
    assert_eq!(out(&[&good[..], &[0]].concat()), Err(Why::Uplinks));
    for (bad, why) in [
        (asks(ALL, [0; 4], [255; 4], (67, 68)), Why::Uplinks),
        (asks(ALL, [0; 4], [255; 4], (68, 68)), Why::Uplinks),
        (asks(ALL, [0; 4], [255; 4], (53, 67)), Why::Uplinks),
        (asks(ALL, [192, 168, 7, 1], [255; 4], (68, 67)), Why::Source),
        (asks(ROUTER, OURS, [255; 4], (68, 67)), Why::Uplinks),
        (asks(ALL, OURS, [192, 168, 7, 1], (68, 67)), Why::Uplinks),
        (asks(ROUTER, OURS, [224, 0, 0, 1], (68, 67)), Why::Uplinks),
        (asks(ROUTER, OURS, [127, 0, 0, 1], (68, 67)), Why::Uplinks),
    ] {
        assert_eq!(out(&bad), Err(why));
    }
    // What is inside: the kind, our address, the three that a server fills
    // in, the card, and the rest of its room.
    let inside = 42;
    for at in (0..4).chain(12..44) {
        let mut bad = good.clone();
        bad[inside + at] ^= 1;
        assert!(out(&bad).is_err(), "{at}");
    }
    // Its number and its time, and which options it asks for.
    for at in (4..12).chain(245..253) {
        let mut other = good.clone();
        other[inside + at] ^= 1;
        assert_eq!(out(&other), Ok(Form::Dhcp), "{at}");
    }
    // Names of a server and a file, the magic word, and all that says what an
    // option is.
    let heads = [240, 241, 242, 243, 244, 253, 254];
    for at in (44..240).chain(heads).chain(257..300) {
        let mut bad = good.clone();
        bad[inside + at] ^= 1;
        assert!(out(&bad).is_err(), "{at}");
    }
    // Its own sum holds the header, and that is right in each of these.
    for (at, byte) in [
        (0, 0x46),
        (6, 0x20),
        (7, 1),
        (9, 6),
        (2, 0),
        (3, 0x49),
        (3, 0x47),
    ] {
        let mut bad = good.clone();
        bad[14 + at] = byte;
        summed(&mut bad[14..]);
        assert!(out(&bad).is_err(), "{at}");
    }
    let mut bad = good.clone();
    bad[24] ^= 1;
    assert_eq!(out(&bad), Err(Why::Broken));
    let mut bad = good;
    bad[39] ^= 1;
    assert_eq!(out(&bad), Err(Why::Broken));
}

impl Rig {
    /// The uplink gives these frames and so many empty slots: how each went.
    fn says(&mut self, frames: &[Vec<u8>], empty: u8) -> Vec<Done> {
        let mut words = vec![EPOCH, 3];
        for (slot, frame) in (0u8..).zip(frames) {
            self.memory.put(Place::Lane(TWO, slot), 0, frame);
            words.push(give(slot, Give::Send(frame.len() as u16 - 14)));
        }
        let first = frames.len() as u8;
        words.extend((first..first + empty).map(|slot| give(slot, Give::Fill)));
        let (answer, ..) = self.ask(uplink(1), EXCHANGE, &words);
        assert_eq!(answer, Answer::Later(TWO));
        let (answers, _) = self.rest();
        let mut all = answers.iter().filter(|(lane, _)| *lane == TWO);
        let (_, words) = all.next().unwrap();
        let all = words[2..]
            .iter()
            .map(|word| crate::calls::came_back(*word).unwrap());
        all.map(|(_, how)| how).collect()
    }

    /// The frames that go out now.
    fn wire(&mut self) -> Vec<Vec<u8>> {
        let gives: Vec<_> = core::iter::from_fn(|| self.filter.work.give()).collect();
        let mut frames = Vec::new();
        for (slot, what) in gives {
            if let Give::Send(length) = what {
                frames.push(self.memory.get(Place::Card(slot), 0, length.into()));
                self.filter.work.back(slot, Back::Sent).unwrap();
            }
        }
        frames
    }

    /// A whole frame comes: whether it was for nobody.
    fn frame(&mut self, frame: &[u8], length: usize) -> bool {
        self.wire();
        let before = self.filter.work.strange();
        self.memory.put(Place::Card(0), 0, frame);
        let came = Back::Filled(length as u16);
        self.filter.work.back(0, came).unwrap();
        self.rest();
        self.filter.work.strange() != before
    }

    /// What the uplink sees: the cable, how many stacks, and who is wanted.
    fn look(&mut self) -> ((u64, bool), u64, Vec<Address>) {
        let (answer, words, _) = self.ask(uplink(1), LOOK, &[]);
        assert!(matches!(answer, Answer::Now(0, _)));
        assert_eq!(words[2].to_le_bytes()[..6], CARD);
        let all = words[3..].chunks(2).map(|two| whole([two[0], two[1]]));
        (cable(words[0]), words[1], all.collect())
    }

    fn port(&mut self, lane: usize) -> u16 {
        self.about(lane).blocks.trailing_zeros() as u16 * 1024
    }

    /// One more second, or so much, is over.
    fn passes(&mut self, time: u64) -> Vec<u8> {
        self.now += time;
        self.filter.is_late(self.now);
        self.rest().1
    }
}

/// With both stacks there, and the network known.
fn known() -> Rig {
    let mut rig = Rig::new();
    rig.begins(0, 1, INTERNET | AROUND);
    rig.begins(1, 1, INTERNET | AROUND);
    assert!(rig.tell(NETWORK, &network()));
    rig.rest();
    rig
}

/// Ask three times who has this one, and wait a second after each.
fn shows(rig: &mut Rig, whose: [u8; 4]) {
    let asks = Arp {
        whose,
        ..Arp::asks([0; 4])
    };
    for _ in 0..3 {
        assert_eq!(rig.says(&[asks.frame()], 0), [Done::Sent]);
        rig.wire();
        rig.now += 1000;
    }
}

/// Another card, which has this address, says so to ours.
fn has(address: [u8; 4]) -> Vec<u8> {
    Arp {
        to: CARD,
        from: OTHER,
        sender: OTHER,
        op: 2,
        address,
        target: CARD,
        whose: [0; 4],
    }
    .frame()
}

#[test]
fn the_uplink_speaks_for_nobody_who_is_there() {
    let kept = Done::Refused(Why::Source);
    let speaks = |rig: &mut Rig| {
        let went = rig.says(&[Arp::answers().frame()], 0)[0];
        rig.wire();
        went
    };
    let mut rig = Rig::new();
    assert!(rig.tell(NETWORK, &network()));
    // The filter was told that it is ours, and has seen nothing.
    assert_eq!(speaks(&mut rig), kept);
    shows(&mut rig, OURS);
    assert_eq!(speaks(&mut rig), Done::Sent);
    // Another network is another question.
    assert!(rig.tell(NETWORK, &[]));
    assert!(rig.tell(NETWORK, &network()));
    assert_eq!(speaks(&mut rig), kept);
    // The one who has it answers, also if the uplink gives no room for it.
    shows(&mut rig, OURS);
    assert!(!rig.frame(&has(OURS), 42));
    assert_eq!(speaks(&mut rig), kept);
    // What another one says, or our own card, is no answer to that.
    shows(&mut rig, OURS);
    rig.frame(&has([192, 168, 7, 9]), 42);
    let own = Arp {
        to: CARD,
        ..Arp::answers()
    };
    rig.frame(&own.frame(), 42);
    assert_eq!(speaks(&mut rig), Done::Sent);
    // To begin anew changes nothing, and another cable does.
    rig.ask(uplink(1), BEGIN, &[]);
    assert_eq!(speaks(&mut rig), Done::Sent);
    for is_in in [false, true] {
        shows(&mut rig, OURS);
        assert_eq!(speaks(&mut rig), Done::Sent);
        rig.filter.cable(!is_in);
        rig.filter.cable(is_in);
        assert_eq!(speaks(&mut rig), kept);
    }
    // Who comes later and says it twice has it.
    shows(&mut rig, OURS);
    assert_eq!(speaks(&mut rig), Done::Sent);
    for went in [Done::Sent, kept] {
        rig.frame(&has(OURS), 42);
        assert_eq!(speaks(&mut rig), went);
    }
    // It was never said to be ours: nobody is the only one to ask as.
    let as_ours = Arp::asks(OURS).frame();
    assert_eq!(rig.says(&[as_ours], 0), [kept]);
}

#[test]
fn the_uplink_sends_its_own_frames_and_no_packets() {
    let mut rig = known();
    shows(&mut rig, OURS);
    let (arp, dhcp) = (Arp::asks(OURS).frame(), discover());
    let packet = udp((FOUR, 68), (FAR, 53));
    let around = [&ROUTER[..], &CARD, &[8, 0], &packet].concat();
    let long = [&dhcp[..], &[0; 400]].concat();
    let all = [arp.clone(), around, dhcp.clone(), long];
    let no = Done::Refused(Why::Uplinks);
    assert_eq!(rig.says(&all, 0), [Done::Sent, no, Done::Sent, no]);
    assert_eq!(rig.wire(), [arp.clone(), dhcp]);
    // And a stack sends no frames: what stands before its packet is ours.
    let port = rig.port(0);
    rig.memory.put(Place::Lane(0, 0), 0, &arp);
    let own = udp((FOUR, port), (FAR, 53));
    assert_eq!(
        rig.sends(0, 1, &[own.clone(), arp[14..].to_vec()], 0)[0],
        Done::Sent
    );
    assert_eq!(rig.wire(), [[&ROUTER[..], &CARD, &[8, 0], &own].concat()]);
    // Nor what is the uplink's.
    let whose = udp((FOUR, port), (FAR, 67));
    assert_eq!(rig.sends(0, 1, &[whose], 0), [no]);
}

/// What an uplink that was taken over could do with a server's addresses.
#[test]
fn nobody_takes_or_spoils_all_addresses() {
    let end = &[255][..];
    let (wanted, server) = ([50, 4, 192, 168, 7, 33], [54, 4, 192, 168, 7, 1]);
    let kind = |kind| [53, 1, kind];
    for (says, good) in [
        (kind(1), Ok(Form::Dhcp)),
        (kind(3), Ok(Form::Dhcp)),
        (kind(4), Ok(Form::Declines)),
        // What a server says, to give one back, and to ask for the rest.
        (kind(0), Err(Why::Uplinks)),
        (kind(2), Err(Why::Uplinks)),
        (kind(5), Err(Why::Uplinks)),
        (kind(7), Err(Why::Uplinks)),
        (kind(8), Err(Why::Uplinks)),
    ] {
        assert_eq!(out(&with(&[&says, &wanted, &server, end])), good);
        assert_eq!(out(&with(&[&server, &wanted, &says, end])), good);
    }
    let all = [&DISCOVERS[..], &wanted, &server, &WANTS, &ROOM];
    assert_eq!(out(&with(&[&all[..], &[end]].concat())), Ok(Form::Dhcp));
    for one in all {
        // Twice, which some servers put together.
        assert!(out(&with(&[&all[..], &[one, end]].concat())).is_err());
    }
    // Another name for whoever asks, also if it is the card's; one in words;
    // that there is more where the server's name is; who passed it on; and
    // something in between that is none.
    for more in [
        &[61, 7, 1, 2, 0, 0, 0, 0, 1][..],
        &[
            61, 7, 1, CARD[0], CARD[1], CARD[2], CARD[3], CARD[4], CARD[5],
        ],
        &[61, 1, 0],
        &[12, 1, 65],
        &[52, 1, 3],
        &[82, 1, 0],
        &[0],
    ] {
        assert_eq!(out(&with(&[&DISCOVERS, more, end])), Err(Why::Uplinks));
        assert_eq!(out(&with(&[more, &DISCOVERS, end])), Err(Why::Uplinks));
        assert_eq!(out(&with(&[&DISCOVERS, end, more])).is_ok(), more == [0]);
    }
    assert_eq!(out(&with(&[end])), Err(Why::Uplinks));
    // No end.
    let long = [&DISCOVERS[..], &WANTS, &ROOM, &wanted, &server].concat();
    let mut frame = discover();
    let cut = frame.len() - 60;
    frame.truncate(cut + long.len());
    frame[cut..].copy_from_slice(&long);
    let length = frame.len() as u16 - 14;
    frame[16..18].copy_from_slice(&length.to_be_bytes());
    frame[38..40].copy_from_slice(&(length - 20).to_be_bytes());
    summed(&mut frame[14..]);
    assert_eq!(out(&frame), Err(Why::Broken));

    // One that declines in ten seconds, also of another uplink.
    let mut rig = known();
    let declines = with(&[&kind(4), &wanted, &server, end]);
    let two = [declines.clone(), declines.clone()];
    let refused = Done::Refused(Why::NoRule);
    assert_eq!(rig.says(&two, 0), [Done::Sent, refused]);
    rig.now += 9_999;
    rig.ask(uplink(1), BEGIN, &[]);
    assert_eq!(rig.says(&two, 0), [refused, refused]);
    assert_eq!(rig.says(&[discover()], 0), [Done::Sent]);
    rig.now += 1;
    assert_eq!(rig.says(&two[..1], 0), [Done::Sent]);
}

#[test]
fn the_uplink_sends_no_more_than_so_many() {
    let mut rig = known();
    shows(&mut rig, OURS);
    let arp = Arp::asks(OURS).frame();
    let count = |went: Vec<Done>| went.iter().filter(|how| **how == Done::Sent).count();
    let bad = Arp {
        address: [1; 4],
        ..Arp::asks(OURS)
    }
    .frame();
    assert_eq!(count(rig.says(&[bad.clone(), bad], 0)), 0);
    let mut sent = [0, 0];
    for _ in 0..4 {
        sent[0] += count(rig.says(&vec![arp.clone(); 4], 0));
        rig.wire();
        sent[1] += count(rig.says(&vec![discover(); 4], 0));
        rig.wire();
    }
    // What it may not send didn't count.
    assert_eq!(sent, [10, 4]);
    let last = rig.says(&[arp.clone(), discover()], 0);
    assert_eq!(last, [Done::Refused(Why::NoRule); 2]);
    // To begin again is no way round it.
    rig.ask(uplink(1), BEGIN, &[]);
    assert_eq!(count(rig.says(&[arp.clone(), discover()], 0)), 0);
    rig.now += 999;
    assert_eq!(count(rig.says(&[arp.clone(), discover()], 0)), 0);
    rig.now += 1;
    assert_eq!(count(rig.says(&[arp, discover()], 0)), 2);
}

/// A server's answer, and nothing of what is inside it is looked at here.
fn answer(to: [u8; 6], ports: (u16, u16)) -> Vec<u8> {
    let mut frame = asks(to, [192, 168, 7, 1], OURS, ports);
    frame[6..12].copy_from_slice(&ROUTER);
    frame
}

#[test]
fn what_is_for_the_uplink_reaches_it_whole_and_nobody_else() {
    let mut rig = known();
    rig.sends(0, 1, &[], 8);
    let filled = |rig: &Rig, slot| rig.memory.get(Place::Lane(TWO, slot), 0, 342);
    rig.says(&[], 4);
    let arp = Arp {
        to: CARD,
        from: OTHER,
        sender: OTHER,
        op: 2,
        address: OURS,
        target: CARD,
        whose: OURS,
    };
    for to in [CARD, ALL] {
        // Filled up, as the shortest that go over a cable are.
        let frame = [&Arp { to, ..arp }.frame()[..], &[0; 18]].concat();
        assert!(!rig.frame(&frame, 60));
        let came = rig.says(&[], 0);
        assert_eq!(came, [Done::Filled(46)]);
        let slot = if to == CARD { 0 } else { 1 };
        assert_eq!(filled(&rig, slot)[..60], frame);
    }
    for (to, slot) in [(CARD, 2), (ALL, 3)] {
        let frame = answer(to, (67, 68));
        assert!(!rig.frame(&frame, 342));
        assert_eq!(rig.says(&[], 0), [Done::Filled(328)]);
        assert_eq!(filled(&rig, slot), frame);
    }
    // With no slot it is lost, and it is known whose.
    assert!(!rig.frame(&answer(CARD, (67, 68)), 342));
    assert_eq!(rig.filter.work.counts(TWO).lost, 1);
    assert_eq!(rig.about(0).came, [0; 2]);

    rig.ask(uplink(1), BEGIN, &[]);
    rig.says(&[], 4);
    let mut six = arp.frame();
    six[17] = 6;
    let mut other = arp.frame();
    other[13] = 7;
    for (frame, length) in [
        (other, 42),
        (Arp { to: OTHER, ..arp }.frame(), 42),
        (arp.frame(), 41),
        (six, 42),
        (answer(OTHER, (67, 68)), 342),
        (answer(CARD, (67, 68)), 341),
        (answer(ALL, (67, 69)), 342),
        (answer(ALL, (66, 68)), 342),
        (answer(CARD, (67, 68)), 1515),
    ] {
        assert!(rig.frame(&frame, length));
    }
    assert_eq!(rig.says(&[], 0), []);
    // And the shortest there is.
    assert!(!rig.frame(&arp.frame(), 42));
    assert_eq!(rig.says(&[], 0), [Done::Filled(28)]);
    // And the longest.
    assert!(!rig.frame(&answer(CARD, (67, 68)), 1514));
    assert_eq!(rig.says(&[], 0), [Done::Filled(1500)]);
}

#[test]
fn a_packet_waits_until_its_receiver_is_found() {
    let mut rig = known();
    let him = "192.168.7.9";
    let packet = udp((FOUR, rig.port(0)), (him, 9));
    rig.look();
    assert_eq!(rig.sends(0, 1, core::slice::from_ref(&packet), 0), []);
    assert_eq!(rig.filter.next(), 1000);
    // The uplink is woken for it, once, and hears of it once.
    assert_eq!(rig.look(), ((0, false), 2, vec![is(him)]));
    assert_eq!(rig.look().2, []);
    rig.now = 400;
    let fact = Fact::Neighbour(is(him), OTHER);
    assert!(rig.tell(MORE, &[fact]));
    rig.rest();
    assert_eq!(rig.wire(), [[&OTHER[..], &CARD, &[8, 0], &packet].concat()]);
    assert_eq!(rig.sends(0, 1, &[], 0), [Done::Sent]);
    // It was used since, and so is the router for what is for elsewhere.
    assert_eq!(rig.look().2, [is(him)]);
    let far = udp((FOUR, rig.port(0)), (FAR, 9));
    rig.sends(0, 1, &[packet.clone(), far], 0);
    assert_eq!(rig.look().2, [is("192.168.7.1"), is(him)]);
    // It is gone, and wanted again.
    assert!(rig.tell(MORE, &[Fact::Gone(is(him))]));
    assert_eq!(rig.sends(0, 1, &[packet], 0), []);
    assert_eq!(rig.look().2, [is(him)]);
    // Nobody is there, and who waits hears it at once.
    assert!(rig.tell(MORE, &[Fact::Gone(is(him))]));
    rig.rest();
    assert_eq!(rig.sends(0, 1, &[], 0), [Done::Refused(Why::NoWay)]);
}

#[test]
fn each_waits_for_its_own_second() {
    let mut rig = known();
    for (lane, him) in [(0, "192.168.7.9"), (1, "192.168.7.10")] {
        let packet = udp((FOUR, rig.port(lane)), (him, 9));
        assert_eq!(rig.sends(lane, 1, &[packet], 0), []);
        rig.now += 300;
    }
    assert_eq!(rig.filter.next(), 1000);
    rig.now = 1000;
    rig.passes(0);
    assert_eq!(rig.sends(0, 1, &[], 0), [Done::Refused(Why::NoWay)]);
    assert_eq!(rig.sends(1, 1, &[], 0), []);
    assert_eq!(rig.filter.next(), 1300);
    rig.passes(300);
    assert_eq!(rig.sends(1, 1, &[], 0), [Done::Refused(Why::NoWay)]);
}

#[test]
fn the_uplink_is_woken_for_what_is_wanted() {
    let mut rig = known();
    let packet = udp((FOUR, rig.port(0)), ("192.168.7.9", 9));
    rig.memory.put(Place::Lane(0, 0), 14, &packet);
    let give = give(0, Give::Send(packet.len() as u16));
    rig.ask(badge(ENTRIES[0], 1, LANE), EXCHANGE, &[EPOCH, 3, give]);
    let (answers, woken) = rig.rest();
    // The lane is answered, and has the packet back later.
    let its = vec![EPOCH, rig.about(0).changes];
    assert_eq!((answers, woken), (vec![(0, its)], vec![TWO]));
    assert_eq!(rig.passes(999), []);
    assert_eq!(rig.passes(1), [0]);
    assert_eq!(rig.sends(0, 1, &[], 0), [Done::Refused(Why::NoWay)]);
    assert_eq!(rig.filter.next(), 86_400_000);
}

#[test]
fn one_lane_wants_only_so_many() {
    let mut rig = known();
    let port = rig.port(0);
    let host = |n: usize| std::format!("192.168.7.{}", 50 + n);
    let to = |n| udp((FOUR, port), (&host(n), 9));
    let no = Done::Refused(Why::NoWay);
    // Two for each of four, and then no more.
    let all: Vec<_> = (0..12).map(|n| to(n % 6)).collect();
    assert_eq!(rig.sends(0, 1, &all, 0), [no; 4]);
    assert_eq!(rig.look().2, [0, 1, 2, 3].map(|n| is(&host(n))));
    // The other one has its own four.
    let other = udp((FOUR, rig.port(1)), (&host(9), 9));
    assert_eq!(rig.sends(1, 1, &[other], 0), []);
    assert_eq!(rig.look().2, [is(&host(9))]);
    // After a second there is place again.
    rig.passes(1000);
    assert_eq!(rig.sends(0, 1, &[], 0), [no; 8]);
    assert_eq!(rig.sends(0, 1, &[to(5)], 0), []);
    assert_eq!(rig.look().2, [is(&host(5))]);
    // Without a router nobody is asked for.
    assert!(rig.tell(NETWORK, &network()[..2]));
    rig.rest();
    let port = rig.port(0);
    let far = udp((FOUR, port), (FAR, 9));
    // Who waited has other ports now.
    let old = Done::Refused(Why::Port);
    assert_eq!(rig.sends(0, 1, &[], 0), [old]);
    assert_eq!(rig.sends(0, 1, &[far], 0), [no]);
}

#[test]
fn all_wants_together_have_an_end() {
    let (mut wants, when) = (Wants::NONE, (5, 10));
    let host = |n: usize| Address::four([10, 0, 1, n as u8]);
    for n in 0..MOST_WANTS {
        let lane = (n / 4) as u8;
        assert_eq!(wants.want(host(n), lane, when), Some((15, true)));
    }
    assert_eq!(wants.want(host(99), 99, when), None);
    // Who wants what another wants takes no place.
    assert_eq!(wants.want(host(3), 99, (14, 10)), Some((15, false)));
    assert!(wants.has(host(3), 14) && !wants.has(host(3), 15) && !wants.has(host(99), 5));
    assert_eq!(wants.want(host(99), 99, (15, 10)), Some((25, true)));
    assert!(!wants.has(host(3), 15));
}

#[test]
fn another_uplink_learns_what_was_told_and_who_is_used() {
    let mut rig = known();
    assert!(rig.tell(MORE, &[Fact::Lasts(600)]));
    rig.look();
    let packet = udp((FOUR, rig.port(0)), ("192.168.7.9", 9));
    rig.sends(0, 1, &[packet], 0);
    rig.look();
    rig.now = 700;
    let changes = rig.about(0).changes;
    let (answer, ..) = rig.ask(uplink(2), BEGIN, &[]);
    assert_eq!(answer, Answer::Bell(TWO.into(), 4));
    let (answer, words, _) = rig.ask(uplink(2), TOLD, &[]);
    assert!(matches!(answer, Answer::Now(0, 9)));
    let facts: Vec<_> = words
        .chunks(FACT)
        .map(|w| Fact::of([w[0], w[1], w[2]]))
        .collect();
    let all = [
        Fact::Lasts(599),
        Fact::Address(is(FOUR), 24, None),
        Fact::Router(is("192.168.7.1")),
    ];
    assert_eq!(facts, all.map(Some));
    // What waits is told anew, and who is known, whether used or not.
    assert_eq!(rig.look().2, [is("192.168.7.9"), is("192.168.7.1")]);
    assert_eq!(rig.about(0).changes, changes);
}

#[test]
fn a_network_ends_if_nobody_says_it_anew() {
    for (says, lasts) in [
        (None, 86_400),
        (Some(60), 60),
        (Some(u32::MAX), 86_400),
        (Some(0), 0),
    ] {
        let mut rig = known();
        rig.now = 5;
        let facts = [&network()[..], says.map(Fact::Lasts).as_slice()].concat();
        assert!(rig.tell(NETWORK, &facts));
        let end = 5 + lasts * 1000;
        assert_eq!(rig.filter.next(), end);
        let left = (end - rig.now).saturating_sub(1);
        rig.passes(left);
        // A day more, and more of it says nothing of its end.
        if lasts == 60 {
            assert!(rig.tell(MORE, &[Fact::Gone(is("192.168.7.9"))]));
            assert!(rig.about(0).four.is_some());
            assert!(rig.tell(MORE, &[Fact::Lasts(90)]));
            rig.passes(89_999);
            assert!(rig.about(0).four.is_some());
        }
        if lasts == 0 {
            rig.passes(0);
        } else {
            let changes = rig.about(0).changes;
            assert_eq!(rig.passes(1), (0..8).collect::<Vec<u8>>());
            assert_eq!(rig.about(0).changes, changes + 1);
        }
        assert_eq!(rig.about(0).four, None);
        assert_eq!(rig.filter.next(), u64::MAX);
        let (answer, ..) = rig.ask(uplink(1), TOLD, &[]);
        assert_eq!(answer, Answer::Now(0, 0));
        assert!(rig.tell(NETWORK, &network()));
        assert!(rig.about(0).four.is_some());
    }
}

#[test]
fn the_uplink_hears_of_the_cable() {
    let mut rig = known();
    assert!(!rig.filter.cable(false));
    assert_eq!(rig.rest().1, []);
    for (is_in, changes) in [(true, 1), (false, 2), (true, 3)] {
        assert!(rig.filter.cable(is_in));
        assert!(!rig.filter.cable(is_in));
        // The uplink first, and then all of them.
        let woken = rig.rest().1;
        assert_eq!((woken[0], woken.len()), (TWO, 9));
        assert_eq!(rig.look().0, (changes, is_in));
    }
}

#[test]
fn the_uplink_has_no_ports_and_no_address() {
    let mut rig = known();
    // All blocks are the two stacks'.
    let blocks = [0, 1].map(|lane| rig.about(lane).blocks);
    assert_eq!(blocks[0] ^ blocks[1], !1);
    let six = is("2001:db8:7::99");
    assert!(!rig.tell(MORE, &[Fact::Address(six, 64, Some(TWO))]));
    assert!(rig.tell(MORE, &[Fact::Address(six, 64, Some(1))]));
}

#[test]
fn a_pace_holds_in_every_second() {
    let mut pace: Pace<3> = Pace::new(1000);
    let went: Vec<u64> = (0..5000).step_by(7).filter(|now| pace.may(*now)).collect();
    assert_eq!(went[..3], [0, 7, 14]);
    assert!(went.windows(4).all(|some| some[3] - some[0] >= 1000));
    assert!(went.len() >= 14);
    let mut none: Pace<0> = Pace::new(1000);
    assert!(!none.may(5) && none.next() == u64::MAX);
}

#[test]
fn the_lanes_are_told_who_knows_names() {
    let mut rig = known();
    let before = rig.about(0);
    assert_eq!((before.names, before.longest), ([[0; 4]; 3], 1500));
    let names = [[9, 9, 9, 9], [192, 168, 7, 1], [0; 4]];
    let facts = [Fact::Names(names), Fact::Longest(1280)];
    assert!(rig.tell(MORE, &facts));
    let after = rig.about(1);
    assert_eq!((after.names, after.longest), (names, 1280));
    // It is a change, of which all hear once, and the ports stay.
    assert_eq!(after.changes, before.changes + 1);
    assert_eq!(rig.about(0).blocks, before.blocks);
    assert_eq!(rig.filter.networks(), 1);
    assert_eq!(rig.rest().1.len(), 8);
    assert!(rig.tell(MORE, &facts));
    assert_eq!(rig.rest().1, []);
    for bad in [
        Fact::Names([[127, 0, 0, 1], [0; 4], [0; 4]]),
        Fact::Names([[0; 4], [0; 4], OURS]),
        Fact::Longest(1279),
        Fact::Longest(1501),
    ] {
        assert!(!rig.tell(MORE, &[bad]), "{bad:?}");
    }
    assert_eq!(rig.about(1), after);
    rig.filter.cable(true);
    let cable = rig.about(0);
    assert_eq!((cable.cable, cable.changes), ((1, true), after.changes + 1));
}
