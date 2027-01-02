#![allow(clippy::indexing_slicing, clippy::unwrap_used, clippy::panic)]
#![allow(clippy::arithmetic_side_effects, clippy::as_conversions)]

use crate::arp::Arp;
use crate::dhcp::{Answer, Grant, Heard, Says};
use crate::lease::{Do, Lease};
use crate::tests::{THEM, US};
use crate::{Four, Hardware, NOBODY};
use columen_rt::secret::Secret;

const SERVER: Four = [10, 0, 2, 1];
const OTHER: Four = [10, 0, 2, 2];
const OURS: Four = [10, 0, 2, 15];
const GRANT: Grant = Grant {
    server: SERVER,
    address: OURS,
    bits: 24,
    router: Some(SERVER),
    names: [None; 3],
    longest: 1500,
    lasts: 800,
    asks: (400, 700),
};

fn direct(says: Heard) -> Answer {
    Answer {
        says,
        card: THEM,
        is_direct: true,
    }
}

fn steps(lease: &mut Lease, now: u64) -> Vec<Do> {
    core::iter::from_fn(|| lease.step(now)).take(20).collect()
}

/// The same, where only what is said to a server matters.
fn said(lease: &mut Lease, now: u64) -> Vec<Says> {
    let all = steps(lease, now).into_iter();
    all.filter_map(|what| match what {
        Do::Send(says, ..) => Some(says),
        _ => None,
    })
    .collect()
}

/// On to what comes next: when, and what is said.
fn next(lease: &mut Lease) -> (u64, Vec<Says>) {
    let now = lease.next();
    (now, said(lease, now))
}

fn new() -> Lease {
    let mut lease = Lease::new(Secret([3, 4]), 1);
    assert_eq!((lease.next(), lease.step(0)), (u64::MAX, None));
    lease.cable(0, true);
    lease
}

/// One that took an offer, at the time nought.
fn takes() -> Lease {
    let mut lease = new();
    // Before we ask nobody offers.
    lease.heard(0, &direct(Heard::Offers(GRANT)));
    assert_eq!(said(&mut lease, 0), [Says::Discover]);
    lease.heard(0, &direct(Heard::Offers(GRANT)));
    let (server, address) = (SERVER, OURS);
    assert_eq!(said(&mut lease, 0), [Says::Takes { server, address }]);
    lease
}

fn probes() -> Lease {
    let mut lease = takes();
    lease.heard(0, &direct(Heard::Grants(GRANT)));
    assert_eq!(steps(&mut lease, 0), [Do::Probe(OURS)]);
    lease
}

/// One whose address it is, since the time nought, and the time now.
fn has() -> (Lease, u64) {
    let mut lease = probes();
    for now in [1000, 2000] {
        assert_eq!(lease.next(), now);
        assert_eq!(steps(&mut lease, now), [Do::Probe(OURS)]);
        assert_eq!(lease.address(), NOBODY);
    }
    assert_eq!(lease.next(), 4000);
    assert_eq!(
        steps(&mut lease, 4000),
        [Do::Has(GRANT, 800_000), Do::Announce(OURS)]
    );
    assert_eq!((lease.address(), lease.next()), (OURS, 400_000));
    (lease, 4000)
}

#[test]
fn nobody_there_is_asked_ever_more_rarely() {
    let mut lease = new();
    let (mut before, mut waits, mut seen) = (0, vec![], vec![]);
    for _ in 0..40 {
        let (now, says) = next(&mut lease);
        assert_eq!(says, [Says::Discover]);
        waits.push(now - before);
        seen.push(lease.number());
        before = now;
    }
    for (wait, about) in waits[1..]
        .iter()
        .zip([4, 8, 16, 32].iter().chain([64; 40].iter()))
    {
        assert!(wait.abs_diff(about * 1000) <= 1000, "{wait} {about}");
    }
    // They aren't all the same, and it is one transaction.
    assert!(waits[5..].iter().any(|wait| wait.abs_diff(64_000) > 300));
    assert!(seen.iter().all(|number| *number == seen[0]));
}

#[test]
fn an_offer_is_taken_four_times_at_most() {
    let mut lease = takes();
    let (server, address) = (SERVER, OURS);
    for about in [4_000, 12_000, 28_000] {
        let (now, says) = next(&mut lease);
        assert!(now.abs_diff(about) <= 3_000, "{now}");
        assert_eq!(says, [Says::Takes { server, address }]);
    }
    let before = lease.number();
    let (_, says) = next(&mut lease);
    assert_eq!(says, [Says::Discover]);
    assert_ne!(lease.number(), before);
}

#[test]
fn only_whose_offer_was_taken_grants_or_refuses_it() {
    let mut lease = takes();
    let before = lease.next();
    let others = Grant {
        server: OTHER,
        ..GRANT
    };
    let another = Grant {
        address: [10, 0, 2, 16],
        ..GRANT
    };
    for says in [
        Heard::Grants(others),
        Heard::Grants(another),
        Heard::Refuses(OTHER),
        Heard::Offers(others),
    ] {
        lease.heard(10, &direct(says));
        assert_eq!(
            (lease.next(), steps(&mut lease, 10)),
            (before, vec![]),
            "{says:?}"
        );
    }
    lease.heard(10, &direct(Heard::Refuses(SERVER)));
    assert_eq!(steps(&mut lease, 10_009), []);
    assert_eq!(said(&mut lease, 10_010), [Says::Discover]);
}

#[test]
fn an_address_is_free_if_nobody_speaks_for_it() {
    let card: Hardware = [2, 0, 0, 0, 0, 5];
    let claims = [
        Arp {
            asks: false,
            from: (card, OURS),
            to: SERVER,
        },
        Arp {
            asks: true,
            from: (card, OURS),
            to: OURS,
        },
        // Somebody asks at the same time whether it is free.
        Arp {
            asks: true,
            from: (card, NOBODY),
            to: OURS,
        },
    ];
    for says in claims {
        let mut lease = probes();
        lease.claims(500, &says);
        let (server, address) = (SERVER, OURS);
        assert_eq!(
            said(&mut lease, 500),
            [Says::Declines { server, address }],
            "{says:?}"
        );
        assert_eq!(steps(&mut lease, 10_499), []);
        assert_eq!(said(&mut lease, 10_500), [Says::Discover]);
    }
    let others = [
        Arp {
            asks: true,
            from: (card, OTHER),
            to: OURS,
        },
        Arp {
            asks: true,
            from: (card, NOBODY),
            to: OTHER,
        },
        Arp {
            asks: false,
            from: (card, NOBODY),
            to: OURS,
        },
        Arp {
            asks: false,
            from: (card, OTHER),
            to: OURS,
        },
    ];
    for says in others {
        let mut lease = probes();
        lease.claims(500, &says);
        assert_eq!(steps(&mut lease, 500), [], "{says:?}");
        assert_eq!(lease.next(), 1000);
    }
}

#[test]
fn what_is_ours_is_defended_once_in_a_while() {
    let (mut lease, now) = has();
    let says = Arp {
        asks: false,
        from: (US, OURS),
        to: OURS,
    };
    let theirs = Arp {
        from: (THEM, OURS),
        ..says
    };
    lease.claims(
        now,
        &Arp {
            from: (THEM, OTHER),
            ..says
        },
    );
    assert_eq!(steps(&mut lease, now), []);
    let defends = [Do::Claimed(THEM), Do::Announce(OURS)];
    for (at, all) in [(0, &defends[..]), (9_999, &[]), (10_000, &defends)] {
        lease.claims(now + at, &theirs);
        assert_eq!(steps(&mut lease, now + at), all, "{at}");
    }
}

#[test]
fn nobody_takes_or_gives_what_was_not_asked_for() {
    let (mut lease, now) = has();
    for says in [
        Heard::Refuses(SERVER),
        Heard::Grants(GRANT),
        Heard::Offers(GRANT),
    ] {
        lease.heard(now, &direct(says));
        assert_eq!(
            (lease.next(), steps(&mut lease, now)),
            (400_000, vec![]),
            "{says:?}"
        );
    }
}

#[test]
fn for_longer_first_one_is_asked_and_then_any() {
    let (mut lease, _) = has();
    let first = lease.number();
    let one = Says::Longer(OURS, Some((SERVER, THEM)));
    assert_eq!(next(&mut lease), (400_000, vec![one]));
    let second = lease.number();
    assert_ne!(first, second);
    let to_all = |says| Answer {
        is_direct: false,
        ..direct(says)
    };
    let others = Grant {
        server: OTHER,
        ..GRANT
    };
    let another = Grant {
        address: [10, 0, 2, 16],
        ..GRANT
    };
    for answer in [
        direct(Heard::Grants(others)),
        direct(Heard::Grants(another)),
        direct(Heard::Refuses(OTHER)),
        to_all(Heard::Grants(GRANT)),
        to_all(Heard::Refuses(SERVER)),
    ] {
        lease.heard(400_001, &answer);
        assert_eq!(steps(&mut lease, 400_001), [], "{answer:?}");
    }
    // Half of what is left each time, and a minute at least.
    assert_eq!(next(&mut lease), (550_000, vec![one]));
    assert_eq!(next(&mut lease), (625_000, vec![one]));
    assert_eq!(next(&mut lease), (685_000, vec![one]));
    assert_eq!(lease.number(), second);
    let all = Says::Longer(OURS, None);
    assert_eq!(next(&mut lease), (700_000, vec![all]));
    assert_ne!(lease.number(), second);
    assert_eq!(next(&mut lease), (760_000, vec![all]));
    assert_eq!(lease.address(), OURS);
    // It counts from the first question.
    lease.heard(790_000, &to_all(Heard::Grants(others)));
    assert_eq!(steps(&mut lease, 790_000), [Do::Has(others, 1_500_000)]);
    assert_eq!(lease.next(), 1_100_000);
}

#[test]
fn it_is_over_when_it_is_over() {
    let (mut lease, _) = has();
    while lease.next() < 800_000 {
        next(&mut lease);
    }
    let all = steps(&mut lease, 800_000);
    assert!(
        matches!(all[..], [Do::Lost, Do::Send(Says::Discover, ..)]),
        "{all:?}"
    );
    assert_eq!(lease.address(), NOBODY);
}

#[test]
fn the_same_network_is_found_anew_each_time() {
    let (mut lease, now) = has();
    lease.cable(now, false);
    assert_eq!(lease.address(), NOBODY);
    lease.cable(now, true);
    assert_eq!(said(&mut lease, now), [Says::Again(OURS)]);
    lease.same();
    assert_eq!(next(&mut lease), (now + 2000, vec![Says::Again(OURS)]));
    // No server, but the router is there. The server is asked at once.
    let now = now + 4000;
    assert_eq!(
        next(&mut lease),
        (now, vec![Says::Longer(OURS, Some((SERVER, THEM)))])
    );
    assert_eq!(lease.address(), OURS);
    // And out and in again: what was so then may not be so now.
    lease.cable(now, false);
    lease.cable(now, true);
    assert_eq!(said(&mut lease, now), [Says::Again(OURS)]);
    next(&mut lease);
    assert_eq!(steps(&mut lease, now + 4000)[0], Do::Lost);
}

#[test]
fn what_it_had_is_over_in_time_whatever_goes_on() {
    for left in [0, 1, 1999, 2000, 3999, 4000] {
        let (mut lease, _) = has();
        let now = 800_000 - left;
        lease.cable(now, false);
        lease.cable(now, true);
        lease.same();
        let mut lost = None;
        let mut at = now;
        while lost.is_none() && at <= 800_000 {
            lost = steps(&mut lease, at).contains(&Do::Lost).then_some(at);
            at = lease.next();
        }
        assert_eq!(lost, Some(800_000), "{left}");
    }
}

#[test]
fn another_instance_draws_other_numbers() {
    let number = |began| {
        let mut lease = Lease::new(Secret([3, 4]), began);
        lease.cable(0, true);
        lease.step(0);
        lease.number()
    };
    assert_ne!(number(1), number(2));
    assert_eq!(number(1), number(1));
}
