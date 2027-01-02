#![allow(clippy::indexing_slicing, clippy::unwrap_used, clippy::panic)]
#![allow(clippy::arithmetic_side_effects, clippy::as_conversions)]

use crate::arp::{self, Arp};
use crate::dhcp::{self, Answer, Grant, Heard, Says};
use crate::table::{self, Do, Table};
use crate::*;

pub(crate) const US: Hardware = [2, 0, 0, 0, 0, 9];
pub(crate) const THEM: Hardware = [2, 0, 0, 0, 0, 1];
const OTHER: Hardware = [2, 0, 0, 0, 0, 7];
const ROUTER: Four = [10, 0, 2, 1];
const OURS: Four = [10, 0, 2, 15];

/// The sum of RFC 1071, in the other usual way.
fn summed(bytes: &[u8]) -> u16 {
    let mut all: u64 = 0;
    for (at, byte) in bytes.iter().enumerate() {
        all += u64::from(*byte) << if at % 2 == 0 { 8 } else { 0 };
    }
    !(all % 0xffff) as u16
}

/// The bytes have their sum in them.
fn is_whole(bytes: &[u8]) -> bool {
    summed(bytes) == 0xffff
}

pub(crate) type Options = Vec<(u8, Vec<u8>)>;

/// What a server sends, by the tables of the RFCs.
pub(crate) struct Reply {
    pub to: Hardware,
    pub from: Hardware,
    pub number: u32,
    pub address: Four,
    pub card: Hardware,
    pub options: Options,
}

pub(crate) fn lease(kind: u8, server: Four, lasts: u32) -> Options {
    vec![
        (53, vec![kind]),
        (54, server.to_vec()),
        (51, lasts.to_be_bytes().to_vec()),
        (1, vec![255, 255, 255, 0]),
        (3, vec![server[0], server[1], server[2], 1]),
    ]
}

impl Reply {
    pub fn new(kind: u8, number: u32, address: Four, server: Four, lasts: u32) -> Reply {
        let (to, from, card) = (US, THEM, US);
        let options = lease(kind, server, lasts);
        Reply {
            to,
            from,
            number,
            address,
            card,
            options,
        }
    }

    fn set(mut self, kind: u8, bytes: &[u8]) -> Reply {
        self.options.retain(|(other, _)| *other != kind);
        self.options.push((kind, bytes.to_vec()));
        self
    }

    fn without(mut self, kind: u8) -> Reply {
        self.options.retain(|(other, _)| *other != kind);
        self
    }

    fn message(&self) -> Vec<u8> {
        let mut all = vec![2, 1, 6, 0];
        all.extend(self.number.to_be_bytes());
        all.extend([0; 8]);
        all.extend(self.address);
        all.extend([0; 8]);
        all.extend(self.card);
        all.resize(236, 0);
        all.extend([99, 130, 83, 99]);
        for (kind, bytes) in &self.options {
            all.extend([*kind, bytes.len() as u8]);
            all.extend(bytes);
        }
        all.push(255);
        all
    }

    pub fn frame(&self) -> Vec<u8> {
        packed(self.to, self.from, &self.message())
    }
}

fn packed(to: Hardware, from: Hardware, message: &[u8]) -> Vec<u8> {
    let (here, there) = ([10, 0, 2, 2], [10, 0, 2, 15]);
    let long = (message.len() + 8) as u16;
    let mut udp = vec![0, 67, 0, 68];
    udp.extend(long.to_be_bytes());
    udp.extend([0, 0]);
    udp.extend(message);
    let mut pseudo = [&here[..], &there[..], &[0, 17][..], &long.to_be_bytes()[..]].concat();
    pseudo.extend(&udp);
    let check = summed(&pseudo).to_be_bytes();
    udp[6..8].copy_from_slice(&check);
    let mut ip = vec![0x45, 0];
    ip.extend((long + 20).to_be_bytes());
    ip.extend([0, 0, 0x40, 0, 64, 17, 0, 0]);
    ip.extend(here);
    ip.extend(there);
    let check = summed(&ip).to_be_bytes();
    ip[10..12].copy_from_slice(&check);
    [&to[..], &from[..], &[8, 0][..], &ip[..], &udp[..]].concat()
}

fn heard(reply: &Reply) -> Option<Heard> {
    dhcp::read(&reply.frame(), US, reply.number).map(|answer| answer.says)
}

fn granted(reply: &Reply) -> Option<Grant> {
    match heard(reply)? {
        Heard::Grants(grant) => Some(grant),
        other => panic!("{other:?}"),
    }
}

fn usual() -> Reply {
    Reply::new(5, 77, OURS, [10, 0, 2, 2], 3600)
}

#[test]
fn arp_is_written_as_the_rfc_has_it() {
    let asks = Arp {
        asks: true,
        from: (US, NOBODY),
        to: ROUTER,
    };
    let whole = [
        255, 255, 255, 255, 255, 255, 2, 0, 0, 0, 0, 9, 8, 6, 0, 1, 8, 0, 6, 4, 0, 1, 2, 0, 0, 0,
        0, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 10, 0, 2, 1,
    ];
    assert_eq!(arp::write(&asks, ALL_CARDS), whole);
    let answers = Arp {
        asks: false,
        from: (US, OURS),
        to: ROUTER,
    };
    let frame = arp::write(&answers, THEM);
    assert_eq!(frame[..6], THEM);
    assert_eq!(
        frame[20..],
        [0, 2, 2, 0, 0, 0, 0, 9, 10, 0, 2, 15, 2, 0, 0, 0, 0, 1, 10, 0, 2, 1]
    );
    assert_eq!(arp::read(&frame, THEM), Some(answers));
    assert_eq!(arp::read(&arp::write(&asks, ALL_CARDS), THEM), Some(asks));
}

#[test]
fn an_arp_frame_with_anything_wrong_says_nothing() {
    let says = Arp {
        asks: false,
        from: (THEM, ROUTER),
        to: OURS,
    };
    let good = arp::write(&says, US);
    assert_eq!(arp::read(&[&good[..], &[0; 18]].concat(), US), Some(says));
    for long in 0..good.len() {
        assert_eq!(arp::read(&good[..long], US), None, "{long}");
    }
    // Only the addresses inside may be others.
    for at in 0..good.len() {
        let mut bad = good;
        bad[at] ^= 0x40;
        let may = (28..32).contains(&at) || (38..42).contains(&at);
        assert_eq!(arp::read(&bad, US).is_some(), may, "{at}");
    }
    // An answer to all is no answer, and neither is our own frame, one from a
    // group, or one that is for nobody.
    assert_eq!(arp::read(&arp::write(&says, ALL_CARDS), US), None);
    for card in [US, [3, 0, 0, 0, 0, 1], [0; 6]] {
        let says = Arp {
            from: (card, ROUTER),
            ..says
        };
        assert_eq!(arp::read(&arp::write(&says, US), US), None, "{card:?}");
    }
    // Nobody asks while an address isn't ours yet, and is answered.
    for asks in [true, false] {
        let says = Arp {
            asks,
            to: NOBODY,
            ..says
        };
        assert_eq!(arp::read(&arp::write(&says, US), US).is_some(), !asks);
    }
}

#[test]
fn only_who_asks_for_ours_is_answered() {
    let asks = Arp {
        asks: true,
        from: (THEM, ROUTER),
        to: OURS,
    };
    let us = (US, OURS);
    let says = Arp {
        asks: false,
        from: us,
        to: ROUTER,
    };
    assert_eq!(table::answer(&asks, us), Some((says, THEM)));
    // Also who asks whether it is free.
    let probes = Arp {
        from: (THEM, NOBODY),
        ..asks
    };
    assert!(table::answer(&probes, us).is_some());
    assert_eq!(table::answer(&Arp { to: ROUTER, ..asks }, us), None);
    assert_eq!(
        table::answer(
            &Arp {
                asks: false,
                ..asks
            },
            us
        ),
        None
    );
    assert_eq!(
        table::answer(
            &Arp {
                from: (THEM, OURS),
                ..asks
            },
            us
        ),
        None
    );
    assert_eq!(
        table::answer(&Arp { to: NOBODY, ..asks }, (US, NOBODY)),
        None
    );
}

#[test]
fn which_addresses_are_hosts_and_near() {
    for no in [
        [0, 0, 0, 1],
        [169, 254, 7, 7],
        [127, 0, 0, 1],
        [224, 0, 0, 1],
        [255; 4],
    ] {
        assert!(!is_hosts(no), "{no:?}");
    }
    assert!(is_hosts(OURS) && is_hosts([223, 255, 255, 1]) && is_hosts([1, 0, 0, 1]));
    assert_eq!(ends([10, 1, 2, 3], 8), ([10, 0, 0, 0], [10, 255, 255, 255]));
    assert_eq!(ends([10, 1, 2, 3], 30), ([10, 1, 2, 0], [10, 1, 2, 3]));
    assert!(are_near([10, 1, 2, 1], [10, 1, 2, 2], 30));
    assert!(!are_near([10, 1, 2, 1], [10, 1, 2, 3], 30));
    assert!(!are_near([10, 1, 2, 0], [10, 1, 2, 2], 30));
    assert!(!are_near([10, 1, 2, 1], [10, 1, 3, 1], 24));
}

/// One reading of what we send, by the RFCs' tables.
pub(crate) struct Sent {
    pub to: Hardware,
    pub ip: (Four, Four),
    pub number: u32,
    pub seconds: u16,
    pub ours: Four,
    pub options: Options,
}

pub(crate) fn sent(frame: &[u8]) -> Sent {
    assert_eq!(frame.len(), 342);
    assert_eq!(frame[6..14], [2, 0, 0, 0, 0, 9, 8, 0]);
    let ip = &frame[14..34];
    assert!(is_whole(ip));
    assert_eq!((ip[0], ip[8], ip[9]), (0x45, 64, 17));
    assert_eq!(u16::from_be_bytes([ip[2], ip[3]]), 328);
    assert_eq!(ip[6..8], [0, 0]);
    let udp = &frame[34..];
    assert_eq!(udp[..6], [0, 68, 0, 67, 1, 52]);
    assert_ne!(udp[6..8], [0, 0]);
    let pseudo = [&ip[12..20], &[0, 17, 1, 52][..], udp].concat();
    assert!(is_whole(&pseudo));
    let all = &udp[8..];
    assert_eq!(all[..4], [1, 1, 6, 0]);
    // No flag, and no address of anybody but ours.
    assert_eq!(all[10..12], [0, 0]);
    assert_eq!(all[16..28], [0; 12]);
    assert_eq!(all[28..34], US);
    assert!(all[34..236].iter().all(|byte| *byte == 0));
    assert_eq!(all[236..240], [99, 130, 83, 99]);
    let (mut at, mut options) = (240, vec![]);
    while all[at] != 255 {
        let end = at + 2 + usize::from(all[at + 1]);
        options.push((all[at], all[at + 2..end].to_vec()));
        at = end;
    }
    assert!(all[at + 1..].iter().all(|byte| *byte == 0));
    let four = |at: usize| -> Four { all[at..at + 4].try_into().unwrap() };
    Sent {
        to: frame[..6].try_into().unwrap(),
        ip: (
            ip[12..16].try_into().unwrap(),
            ip[16..20].try_into().unwrap(),
        ),
        number: u32::from_be_bytes(four(4)),
        seconds: u16::from_be_bytes([all[8], all[9]]),
        ours: four(12),
        options,
    }
}

#[test]
fn each_question_is_as_the_rfc_has_it() {
    let (server, address) = ([10, 0, 2, 2], OURS);
    let wants = (55, vec![1, 3, 6, 26, 51, 54, 58, 59]);
    let room = (57, vec![5, 220]);
    let (asked, by) = ((50, address.to_vec()), (54, server.to_vec()));
    let all = (ALL_CARDS, (NOBODY, ALL), NOBODY);
    let direct = Some((server, THEM));
    let cases = [
        (Says::Discover, 1, vec![], all),
        (Says::Takes { server, address }, 3, vec![&asked, &by], all),
        (Says::Again(address), 3, vec![&asked], all),
        (
            Says::Longer(address, None),
            3,
            vec![],
            (ALL_CARDS, (address, ALL), address),
        ),
        (
            Says::Longer(address, direct),
            3,
            vec![],
            (THEM, (address, server), address),
        ),
        (
            Says::Declines { server, address },
            4,
            vec![&asked, &by],
            all,
        ),
    ];
    for (says, kind, more, (to, ip, ours)) in cases {
        let frame = dhcp::write(says, US, 0x1234_5678, 9).unwrap();
        let sent = sent(&frame);
        assert_eq!((sent.to, sent.ip, sent.ours), (to, ip, ours), "{says:?}");
        assert_eq!((sent.number, sent.seconds), (0x1234_5678, 9));
        let mut options = vec![(53, vec![kind])];
        options.extend(more.into_iter().cloned());
        if kind != 4 {
            options.extend([wants.clone(), room.clone()]);
        }
        assert_eq!(sent.options, options, "{says:?}");
    }
    // The sum is right whatever is in it, also when it would be nought.
    for number in 0..0x1_0100u32 {
        let frame = dhcp::write(Says::Discover, US, number, 0).unwrap();
        assert_ne!(frame[40..42], [0, 0], "{number}");
    }
}

#[test]
fn a_grant_is_read_with_all_that_is_believed() {
    let reply = usual()
        .set(
            6,
            &[10, 0, 2, 3, 0, 0, 0, 0, 9, 9, 9, 9, 1, 1, 1, 1, 8, 8, 8, 8],
        )
        .set(26, &[5, 120])
        .set(58, &1000u32.to_be_bytes())
        .set(59, &2000u32.to_be_bytes());
    let grant = Grant {
        server: [10, 0, 2, 2],
        address: OURS,
        bits: 24,
        router: Some(ROUTER),
        names: [Some([10, 0, 2, 3]), Some([9; 4]), Some([1; 4])],
        longest: 1400,
        lasts: 3600,
        asks: (1000, 2000),
    };
    assert_eq!(granted(&reply), Some(grant));
    let answer = Answer {
        says: Heard::Grants(grant),
        card: THEM,
        is_direct: true,
    };
    assert_eq!(dhcp::read(&reply.frame(), US, 77), Some(answer));
    let to_all = Reply {
        to: ALL_CARDS,
        ..reply
    };
    let answer = Answer {
        is_direct: false,
        ..answer
    };
    assert_eq!(dhcp::read(&to_all.frame(), US, 77), Some(answer));
    let offer = to_all.set(53, &[2]);
    assert_eq!(heard(&offer), Some(Heard::Offers(grant)));
    // A refusal needs no more than who it is from.
    let options = vec![(54, vec![10, 0, 2, 2]), (53, vec![6])];
    let no = Reply {
        options,
        address: NOBODY,
        ..usual()
    };
    assert_eq!(heard(&no), Some(Heard::Refuses([10, 0, 2, 2])));
}

#[test]
fn an_answer_with_anything_wrong_says_nothing() {
    let reply = usual();
    let good = reply.frame();
    assert!(dhcp::read(&[&good[..], &[0; 9]].concat(), US, 77).is_some());
    for long in 0..good.len() {
        assert_eq!(dhcp::read(&good[..long], US, 77), None, "{long}");
    }
    // Every bit beyond the cards' addresses and the kind of service is held
    // by a sum, or by what it must be.
    for bit in 12 * 8..good.len() * 8 {
        let mut bad = good.clone();
        bad[bit / 8] ^= 1 << (bit % 8);
        assert_eq!(dhcp::read(&bad, US, 77), None, "{bit}");
    }
    // A packet may be without a sum.
    let mut bare = good.clone();
    bare[40..42].fill(0);
    assert!(dhcp::read(&bare, US, 77).is_some());
    assert_eq!(dhcp::read(&good, US, 78), None);
    assert_eq!(dhcp::read(&good, OTHER, 77), None);
    for from in [US, [1, 0, 0, 0, 0, 1], [0; 6]] {
        assert_eq!(heard(&Reply { from, ..usual() }), None, "{from:?}");
    }
    assert_eq!(
        heard(&Reply {
            to: OTHER,
            ..usual()
        }),
        None
    );
    assert_eq!(
        heard(&Reply {
            card: OTHER,
            ..usual()
        }),
        None
    );
    // The fixed part of the message, where the sums are right.
    let message = reply.message();
    for at in (0..8).chain(16..20).chain(28..34).chain(236..240) {
        let mut bad = message.clone();
        bad[at] ^= 0x80;
        let frame = packed(US, THEM, &bad);
        // Whether it was passed on, and our address, are not checked here.
        let may = at == 3 || (17..20).contains(&at);
        let same = dhcp::read(&frame, US, 77) == dhcp::read(&good, US, 77);
        assert_eq!(same, at == 3, "{at}");
        assert!(may || dhcp::read(&frame, US, 77).is_none(), "{at}");
    }
}

#[test]
fn a_part_or_a_header_with_options_is_refused() {
    for (at, byte) in [
        (20, 0x20),
        (20, 0x1f),
        (21, 1),
        (14, 0x46),
        (14, 0x65),
        (23, 6),
    ] {
        let mut frame = usual().frame();
        frame[at] = byte;
        frame[24..26].fill(0);
        let check = summed(&frame[14..34]).to_be_bytes();
        frame[24..26].copy_from_slice(&check);
        assert_eq!(dhcp::read(&frame, US, 77), None, "{at} {byte:#x}");
    }
}

#[test]
fn options_are_taken_once_and_whole() {
    for kind in [1, 3, 6, 26, 51, 53, 54, 58, 59] {
        let bytes: &[u8] = match kind {
            53 => &[5],
            26 => &[5, 220],
            _ => &[10, 0, 2, 2],
        };
        let mut reply = usual().without(kind);
        reply
            .options
            .extend([(kind, bytes.to_vec()), (kind, bytes.to_vec())]);
        assert_eq!(heard(&reply), None, "{kind}");
    }
    // What isn't believed may be there as often as they like, also a route.
    let mut reply = usual();
    let plain = granted(&reply);
    for kind in [121, 249, 252, 12, 15, 33, 121] {
        reply.options.push((kind, vec![0, 10, 0, 2, 66]));
    }
    reply.options.push((114, vec![]));
    assert_eq!(granted(&reply), plain);
    // Each must be there, and as long as it is.
    for kind in [1, 51, 53, 54] {
        assert_eq!(heard(&usual().without(kind)), None, "{kind}");
        for long in [0, 2, 3, 5, 8] {
            let reply = usual().set(kind, &vec![1; long]);
            assert_eq!(heard(&reply), None, "{kind} {long}");
        }
    }
    assert_eq!(heard(&usual().set(3, &[10, 0, 2])), None);
    for kind in [0, 1, 3, 4, 7, 8] {
        assert_eq!(heard(&usual().set(53, &[kind])), None, "{kind}");
    }
    // No end, and one that goes beyond it; nothings between are fine.
    let message = usual().message();
    let (_, open) = message.split_last().unwrap();
    assert_eq!(dhcp::read(&packed(US, THEM, open), US, 77), None);
    let beyond = [open, &[12, 3, 1, 255]].concat();
    assert_eq!(dhcp::read(&packed(US, THEM, &beyond), US, 77), None);
    let filled = [open, &[0, 0, 255, 9, 9]].concat();
    assert!(dhcp::read(&packed(US, THEM, &filled), US, 77).is_some());
}

#[test]
fn a_network_has_to_be_one() {
    let with = |mask: [u8; 4]| heard(&usual().set(1, &mask).without(3)).is_some();
    assert!(with([255, 0, 0, 0]) && with([255, 255, 255, 224]) && with([255, 255, 255, 192]));
    for mask in [
        [254, 0, 0, 0],
        [255, 0, 255, 0],
        [255; 4],
        [255, 255, 255, 254],
        [0; 4],
    ] {
        assert!(!with(mask), "{mask:?}");
    }
    for address in [
        [0; 4],
        [127, 0, 0, 1],
        [224, 1, 1, 1],
        [10, 0, 2, 0],
        [10, 0, 2, 255],
    ] {
        let reply = Reply {
            address,
            ..usual().without(3)
        };
        assert_eq!(heard(&reply), None, "{address:?}");
    }
    for router in [OURS, [10, 0, 3, 1], [10, 0, 2, 0], [10, 0, 2, 255], [0; 4]] {
        assert_eq!(heard(&usual().set(3, &router)), None, "{router:?}");
    }
    for server in [[0; 4], [127, 0, 0, 1], [255; 4]] {
        assert_eq!(heard(&usual().set(54, &server)), None, "{server:?}");
    }
    let two = granted(&usual().set(3, &[10, 0, 2, 9, 10, 0, 2, 8])).unwrap();
    assert_eq!(two.router, Some([10, 0, 2, 9]));
    assert_eq!(granted(&usual().without(3)).unwrap().router, None);
    let names = granted(&usual().set(6, &[[10, 0, 2, 255], OURS, [0; 4], [9; 4]].concat()));
    assert_eq!(names.unwrap().names, [Some([9; 4]), None, None]);
}

#[test]
fn times_and_lengths_are_held_to_what_is_bearable() {
    let times = |lasts: u32, renew: u32, rebind: u32| {
        let reply = usual().set(51, &lasts.to_be_bytes());
        let reply = reply
            .set(58, &renew.to_be_bytes())
            .set(59, &rebind.to_be_bytes());
        let grant = granted(&reply).unwrap();
        (grant.lasts, grant.asks)
    };
    assert_eq!(times(3600, 1000, 2000), (3600, (1000, 2000)));
    assert_eq!(times(0, 0, 0), (60, (30, 53)));
    assert_eq!(
        times(u32::MAX, u32::MAX, u32::MAX),
        (604_800, (302_400, 529_200))
    );
    // Too early, in the wrong order, too near, and after the end.
    for (renew, rebind) in [(449, 2000), (2000, 1000), (1000, 1224), (1000, 3376)] {
        assert_eq!(times(3600, renew, rebind), (3600, (1800, 3150)), "{renew}");
    }
    assert_eq!(times(3600, 450, 675), (3600, (450, 675)));
    assert_eq!(times(3600, 3150, 3375), (3600, (3150, 3375)));
    for (says, longest) in [
        (0, 1500),
        (1279, 1500),
        (1280, 1280),
        (1500, 1500),
        (9000, 1500),
    ] {
        let says = u16::to_be_bytes(says);
        assert_eq!(granted(&usual().set(26, &says)).unwrap().longest, longest);
    }
}

fn says(asks: bool, card: Hardware, address: Four) -> Arp {
    Arp {
        asks,
        from: (card, address),
        to: OURS,
    }
}

/// All that it has to do by now.
fn steps(table: &mut Table, now: u64) -> Vec<Do> {
    let all: Vec<Do> = core::iter::from_fn(|| table.step(now)).take(200).collect();
    assert!(all.len() < 200, "it never ends");
    assert!(table.next().is_none_or(|next| next > now));
    all
}

#[test]
fn a_neighbour_is_known_by_its_answer_alone() {
    let him = [10, 0, 2, 20];
    let mut table = Table::new(None);
    assert_eq!(table.next(), None);
    for asks in [false, true] {
        assert_eq!(table.heard(0, &says(asks, THEM, him)), None);
    }
    assert_eq!(table.wants(5, him), None);
    // Not before it was asked for.
    assert_eq!(table.heard(5, &says(false, OTHER, him)), None);
    assert_eq!(steps(&mut table, 5), [Do::Ask(him, ALL_CARDS)]);
    assert_eq!(table.heard(6, &says(true, OTHER, him)), None);
    assert_eq!(table.heard(6, &says(false, OTHER, [10, 0, 2, 21])), None);
    assert_eq!(table.card(him), None);
    assert_eq!(
        table.heard(7, &says(false, THEM, him)),
        Some(Do::Is(him, THEM))
    );
    assert_eq!(table.card(him), Some(THEM));
    assert_eq!(steps(&mut table, 2000), []);
    // Nobody had a packet for it, so it goes without a question.
    let end = 7 + 19 * 60_000;
    assert_eq!(table.next(), Some(end));
    assert_eq!(steps(&mut table, end), [Do::IsNot(him)]);
    assert_eq!((table.card(him), table.next()), (None, None));
}

#[test]
fn an_answer_that_comes_too_late_is_none() {
    let him = [10, 0, 2, 20];
    for late in [999, 1000] {
        let mut table = Table::new(None);
        table.wants(0, him);
        // Nobody had time to do the steps between.
        assert_eq!(table.step(0), Some(Do::Ask(him, ALL_CARDS)));
        let heard = table.heard(late, &says(false, THEM, him));
        assert_eq!(heard.is_some(), late == 999);
    }
}

#[test]
fn nobody_there_is_known_within_a_second() {
    let (him, mut table) = ([10, 0, 2, 20], Table::new(None));
    table.wants(0, him);
    let ask = Do::Ask(him, ALL_CARDS);
    for now in [0, 333, 666] {
        assert_eq!(steps(&mut table, now), [ask], "{now}");
        assert_eq!(steps(&mut table, now + 332), []);
    }
    assert_eq!(steps(&mut table, 999), [Do::IsNot(him)]);
    assert_eq!(table.next(), None);
}

#[test]
fn who_is_used_is_asked_again_and_stays() {
    let (him, mut table) = ([10, 0, 2, 20], Table::new(None));
    table.wants(0, him);
    steps(&mut table, 0);
    table.heard(0, &says(false, THEM, him));
    table.wants(50, him);
    let end = 19 * 60_000;
    assert_eq!(steps(&mut table, end - 1), []);
    assert_eq!(steps(&mut table, end), [Do::Ask(him, THEM)]);
    // Another's answer doesn't count, and its own does.
    assert_eq!(table.heard(end + 1, &says(false, OTHER, him)), None);
    assert_eq!(table.card(him), Some(THEM));
    assert_eq!(
        table.heard(end + 2, &says(false, THEM, him)),
        Some(Do::Is(him, THEM))
    );
    assert_eq!(table.next(), Some(2 * end + 2));
    // The next time it has to be used anew.
    assert_eq!(steps(&mut table, 2 * end + 2), [Do::IsNot(him)]);
}

#[test]
fn a_claim_moves_nobody_who_is_still_there() {
    let mut table = Table::new(Some(ROUTER));
    table.begins(0);
    assert_eq!(steps(&mut table, 0), [Do::Ask(ROUTER, ALL_CARDS)]);
    table.heard(1, &says(false, THEM, ROUTER));
    for asks in [true, false] {
        let now = if asks { 100_000 } else { 200_000 };
        let forged = says(asks, OTHER, ROUTER);
        assert_eq!(table.heard(now, &forged), Some(Do::Claims(ROUTER, OTHER)));
        assert_eq!(steps(&mut table, now), [Do::Ask(ROUTER, THEM)]);
        assert_eq!(table.heard(now + 1, &forged), None);
        assert_eq!(table.card(ROUTER), Some(THEM));
        assert_eq!(
            table.heard(now + 2, &says(false, THEM, ROUTER)),
            Some(Do::Is(ROUTER, THEM))
        );
        // Not again for a minute, however often it is said.
        for more in 3..1000 {
            assert_eq!(table.heard(now + more, &forged), None);
        }
        assert_eq!(steps(&mut table, now + 1000), []);
    }
    // The old one is gone: three questions, then it is asked of all.
    let now = 300_000;
    table.heard(now, &says(false, OTHER, ROUTER));
    for second in 0..3 {
        assert_eq!(
            steps(&mut table, now + second * 1000),
            [Do::Ask(ROUTER, THEM)]
        );
        assert_eq!(table.card(ROUTER), Some(THEM));
    }
    let now = now + 3000;
    assert_eq!(
        steps(&mut table, now),
        [Do::IsNot(ROUTER), Do::Ask(ROUTER, ALL_CARDS)]
    );
    assert_eq!(
        table.heard(now + 1, &says(false, OTHER, ROUTER)),
        Some(Do::Is(ROUTER, OTHER))
    );
}

#[test]
fn the_router_is_asked_for_until_it_is_there() {
    let mut table = Table::new(Some(ROUTER));
    table.begins(0);
    let mut asked = 0;
    for now in (0..60_000).step_by(37) {
        for what in steps(&mut table, now) {
            asked += u32::from(what == Do::Ask(ROUTER, ALL_CARDS));
        }
    }
    assert!((27..=33).contains(&asked), "{asked}");
    while steps(&mut table, 61_000) != [Do::Ask(ROUTER, ALL_CARDS)] {
        let now = table.next().unwrap();
        if steps(&mut table, now) == [Do::Ask(ROUTER, ALL_CARDS)] {
            let heard = table.heard(now, &says(false, THEM, ROUTER));
            assert_eq!(heard, Some(Do::Is(ROUTER, THEM)));
            // It is kept though nobody sends there.
            assert_eq!(
                steps(&mut table, now + 19 * 60_000),
                [Do::Ask(ROUTER, THEM)]
            );
            return;
        }
    }
}

#[test]
fn who_was_used_longest_ago_makes_place_but_never_the_router() {
    let mut table = Table::new(Some(ROUTER));
    table.begins(0);
    let host = |n: u64| [10, 0, 2, 20 + n as u8];
    for n in 0..63 {
        assert_eq!(table.wants(n + 1, host(n)), None, "{n}");
    }
    table.wants(100, host(0));
    assert_eq!(table.wants(101, host(63)), Some(Do::IsNot(host(1))));
    assert_eq!(table.wants(102, host(64)), Some(Do::IsNot(host(2))));
    for n in 0..120 {
        assert_ne!(table.wants(103 + n, host(65 + n)), Some(Do::IsNot(ROUTER)));
    }
    assert_eq!(table.step(500), Some(Do::Ask(ROUTER, ALL_CARDS)));
}

#[test]
fn many_questions_take_their_time_and_all_get_their_answer() {
    let mut table = Table::new(Some(ROUTER));
    let host = |n: u8| [10, 0, 2, 100 + n];
    for n in 0..60 {
        table.wants(u64::from(n), host(n));
    }
    table.begins(70);
    let (mut asked, mut known) = (vec![], 0);
    let mut now = 70;
    while known < 61 {
        assert!(now < 60_000, "{known}");
        for what in steps(&mut table, now) {
            let Do::Ask(address, _) = what else { continue };
            asked.push((now, address));
            let is = table.heard(now, &says(false, THEM, address));
            known += u32::from(is == Some(Do::Is(address, THEM)));
        }
        now = table.next().unwrap();
    }
    assert_eq!(asked[0].1, ROUTER);
    assert_eq!(asked.len(), 61);
    for some in asked.windows(6) {
        assert!(some[5].0 - some[0].0 >= 1000);
    }
}

#[test]
fn the_router_waits_for_its_turn_like_all_and_says_until_when() {
    let mut table = Table::new(Some(ROUTER));
    table.begins(0);
    steps(&mut table, 0);
    table.heard(0, &says(false, THEM, ROUTER));
    let due = 19 * 60_000;
    for n in 0..5 {
        table.wants(due - 1, [10, 0, 2, 50 + n]);
    }
    assert_eq!(steps(&mut table, due - 1).len(), 5);
    assert_eq!(steps(&mut table, due), []);
    assert_eq!(table.next(), Some(due + 999));
    assert_eq!(table.step(due + 999), Some(Do::Ask(ROUTER, THEM)));
}

#[test]
fn what_is_for_another_card_or_program_is_left_alone() {
    let asks = Arp {
        asks: true,
        from: (THEM, ROUTER),
        to: OURS,
    };
    assert_eq!(arp::read(&arp::write(&asks, US), US), Some(asks));
    assert_eq!(arp::read(&arp::write(&asks, OTHER), US), None);
    // The ports and the length of UDP, one at a time, in a packet without a
    // sum that would hold them too.
    let mut good = usual().frame();
    good[40..42].fill(0);
    assert!(dhcp::read(&good, US, 77).is_some());
    for at in 34..40 {
        let mut bad = good.clone();
        bad[at] ^= 1;
        assert_eq!(dhcp::read(&bad, US, 77), None, "{at}");
    }
}

#[test]
fn what_another_instance_had_is_checked_like_a_grant() {
    let had = Grant::had(OURS, 24, Some(ROUTER), 80).unwrap();
    assert_eq!((had.address, had.router), (OURS, Some(ROUTER)));
    assert_eq!((had.server, had.lasts, had.asks), (NOBODY, 80, (40, 70)));
    assert!(Grant::had(OURS, 24, None, 80).is_some());
    for (address, bits, router, lasts) in [
        (OURS, 24, Some(ROUTER), 0),
        (OURS, 31, None, 80),
        (OURS, 7, None, 80),
        (OURS, 24, Some([10, 0, 3, 1]), 80),
        ([10, 0, 2, 255], 24, None, 80),
        ([127, 0, 0, 1], 8, None, 80),
    ] {
        assert_eq!(
            Grant::had(address, bits, router, lasts),
            None,
            "{address:?}"
        );
    }
}
