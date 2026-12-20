//! Capabilities passed in a message (kernel spec §3.3, §4.2, §6.1; review
//! findings C3-4, C6-3, C31-4).
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use columen_model::{
    Accept, Access, Cap, Error, Give, JoinOutcome, JoinRules, JoinStep, Joined, KernelCall, Kind,
    Kinds, ObjId, Progress, Reach, Rights, SlotAddr, SlotRef, State, MAX_DEPTH, MAX_MESSAGE_CAPS,
};

const CN: usize = 16;
type S = State<20, CN>;
const BIG: u32 = 1_000_000;

fn slot(cnode: ObjId, index: u16) -> SlotRef {
    SlotRef { cnode, index }
}
fn root(index: u16) -> SlotRef {
    slot(S::ROOT_CNODE, index)
}
// The root task's own capabilities.
const ENDPOINT: u16 = 4;
const FRAME: u16 = 5;
const SPACE: u16 = 6;
const TABLE: u16 = 7;
const OTHER: u16 = 9;
const SPARE: u16 = 10;
// The sender's CNode: its endpoint capability; a frame capability, mapped
// writable; a co-owner's capability to another endpoint; a read-only one
// to the same; a free slot.
const VIA: u16 = 0;
const MAPPED: u16 = 1;
const OWNED: u16 = 2;
const WEAK: u16 = 3;
// The receiver's CNode: its endpoint capability, three free slots, and a
// slot that is taken.
const AT: u16 = 0;
const TAKEN: u16 = 4;
const BADGE: u64 = 7;

struct World {
    s: S,
    sender: ObjId,
    receiver: ObjId,
    accept: Accept,
}

impl World {
    fn from(&self, index: u16) -> SlotRef {
        slot(self.sender, index)
    }
    fn to(&self, index: u16) -> SlotRef {
        slot(self.receiver, index)
    }
    fn send(&mut self, items: &[(u16, Give)], into: &[u16]) -> Result<u64, Error> {
        let items: Vec<_> = items.iter().map(|(i, g)| (self.from(*i), *g)).collect();
        let into: Vec<_> = into.iter().map(|i| self.to(*i)).collect();
        self.s
            .send(self.from(VIA), &items, self.to(AT), &into, self.accept)
    }
}

fn rw() -> Rights {
    Rights::READ.union(Rights::WRITE)
}

/// A sender whose endpoint capability has the rights `via`, and a
/// receiver whose has `at`.
fn world(via: Rights, at: Rights) -> World {
    let mut s = S::boot_full(20).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    s.retype(u, Kind::CNode, 0, &[root(2), root(3)]).unwrap();
    let sender = s.cap(root(2)).unwrap().unwrap().obj;
    let receiver = s.cap(root(3)).unwrap().unwrap().obj;
    s.retype(u, Kind::Endpoint, 0, &[root(ENDPOINT), root(OTHER)])
        .unwrap();
    s.retype(u, Kind::Frame, 0, &[root(FRAME)]).unwrap();
    s.retype(u, Kind::AddressSpace, 0, &[root(SPACE)]).unwrap();
    s.retype(u, Kind::PageTable, 0, &[root(TABLE)]).unwrap();
    s.map_table(root(TABLE), root(SPACE)).unwrap();
    s.mint(root(ENDPOINT), slot(sender, VIA), via, BADGE)
        .unwrap();
    s.copy(root(ENDPOINT), slot(receiver, AT), at).unwrap();
    s.copy(root(FRAME), slot(sender, MAPPED), rw()).unwrap();
    s.map(slot(sender, MAPPED), root(SPACE), Access::Write, None)
        .unwrap();
    s.copy_owner(root(OTHER), slot(sender, OWNED), Rights::ALL)
        .unwrap();
    s.copy(root(OTHER), slot(sender, WEAK), Rights::READ)
        .unwrap();
    s.copy(root(OTHER), slot(receiver, TAKEN), Rights::READ)
        .unwrap();
    s.check().unwrap();
    World {
        s,
        sender,
        receiver,
        accept: Accept::ANY,
    }
}

fn granting() -> World {
    world(Rights::WRITE.union(Rights::GRANT), Rights::READ)
}

#[test]
fn sending_needs_write_passing_capabilities_needs_grant_and_receiving_needs_read() {
    // A message with no capability needs no grant right.
    let mut w = world(Rights::WRITE, Rights::READ);
    assert_eq!(w.send(&[], &[1]), Ok(BADGE));
    let before = w.s.clone();
    assert_eq!(w.send(&[(WEAK, Give::Move)], &[1]), Err(Error::NoRights));
    assert_eq!(
        w.send(&[(WEAK, Give::Copy(Rights::READ))], &[1]),
        Err(Error::NoRights)
    );
    assert_eq!(w.s, before);
    // Grant without write is not a send.
    let mut w = world(Rights::READ.union(Rights::GRANT), Rights::READ);
    assert_eq!(w.send(&[], &[]), Err(Error::NoRights));
    // The receiver must be able to receive.
    let mut w = world(Rights::WRITE.union(Rights::GRANT), Rights::WRITE);
    assert_eq!(w.send(&[], &[]), Err(Error::NoRights));
    // Both at the same endpoint, and it is an endpoint.
    let mut w = granting();
    let (via, at) = (w.from(VIA), w.to(AT));
    assert_eq!(
        w.s.send(via, &[], w.to(TAKEN), &[], Accept::ANY),
        Err(Error::BadArgument)
    );
    assert_eq!(
        w.s.send(w.from(MAPPED), &[], at, &[], Accept::ANY),
        Err(Error::WrongKind)
    );
    assert_eq!(
        w.s.send(via, &[], w.from(MAPPED), &[], Accept::ANY),
        Err(Error::WrongKind)
    );
    assert_eq!(
        w.s.send(via, &[], w.to(1), &[], Accept::ANY),
        Err(Error::EmptySlot)
    );
    assert_eq!(w.send(&[(WEAK, Give::Move)], &[1]), Ok(BADGE));
    w.s.check().unwrap();
}

/// Review finding C6-3: what is given away arrives whole, and unmapped.
#[test]
fn a_capability_given_away_is_moved_and_arrives_unmapped() {
    let mut w = granting();
    let frame = w.s.cap(root(FRAME)).unwrap().unwrap().obj;
    let owned = w.s.cap(w.from(OWNED)).unwrap().unwrap();
    assert!(w.s.mapping(w.from(MAPPED)).unwrap().is_some());
    assert_eq!(w.s.seal(root(FRAME)), Err(Error::MappingConflict));
    let (caps_frame, caps_other) = (w.s.caps_to(frame), w.s.caps_to(owned.obj));
    assert_eq!(
        w.send(&[(MAPPED, Give::Move), (OWNED, Give::Move)], &[1, 2, 3]),
        Ok(BADGE)
    );
    w.s.check().unwrap();
    assert_eq!(w.s.cap(w.from(MAPPED)), Ok(None));
    assert_eq!(w.s.cap(w.from(OWNED)), Ok(None));
    let got = w.s.cap(w.to(1)).unwrap().unwrap();
    assert_eq!((got.obj, got.rights), (frame, rw()));
    // No mapping came with it, and none was left behind.
    assert_eq!(w.s.mapping(w.to(1)), Ok(None));
    assert_eq!(w.s.seal(root(FRAME)), Ok(()));
    // The owner's right moves with a capability given away.
    assert_eq!(w.s.cap(w.to(2)), Ok(Some(owned)));
    assert_eq!(w.s.cap(w.to(3)), Ok(None));
    assert_eq!(
        (w.s.caps_to(frame), w.s.caps_to(owned.obj)),
        (caps_frame, caps_other)
    );
    // It kept its place in the tree: whoever could revoke it still can.
    assert_eq!(w.s.revoke(root(FRAME), BIG), Ok(Progress::Done));
    assert_eq!(w.s.cap(w.to(1)), Ok(None));
    w.s.check().unwrap();
}

#[test]
fn a_capability_the_sender_keeps_is_copied_one_level_down_without_the_owners_right() {
    let mut w = granting();
    let owned = w.s.cap(w.from(OWNED)).unwrap().unwrap();
    assert!(owned.rights.contains(Rights::REVOKE));
    assert_eq!(
        w.send(
            &[
                (OWNED, Give::Copy(Rights::ALL)),
                (MAPPED, Give::Copy(Rights::READ))
            ],
            &[1, 2]
        ),
        Ok(BADGE)
    );
    w.s.check().unwrap();
    assert_eq!(w.s.cap(w.from(OWNED)), Ok(Some(owned)));
    let got = w.s.cap(w.to(1)).unwrap().unwrap();
    assert_eq!(got.obj, owned.obj);
    assert_eq!(got.rights, Rights::ALL.without(Rights::REVOKE));
    assert_eq!(w.s.cap(w.to(2)).unwrap().unwrap().rights, Rights::READ);
    // The sender's mapping stays the sender's.
    assert!(w.s.mapping(w.from(MAPPED)).unwrap().is_some());
    assert_eq!(w.s.mapping(w.to(2)), Ok(None));
    // The sender takes back what it handed out.
    assert_eq!(w.s.revoke(w.from(OWNED), BIG), Ok(Progress::Done));
    assert_eq!(w.s.cap(w.to(1)), Ok(None));
    assert!(w.s.cap(w.to(2)).unwrap().is_some());
    w.s.check().unwrap();
}

#[test]
fn a_send_that_cannot_deliver_everything_delivers_nothing() {
    let all = [
        (MAPPED, Give::Move),
        (OWNED, Give::Copy(Rights::ALL)),
        (WEAK, Give::Move),
    ];
    type Case<'a> = (&'a [(u16, Give)], &'a [u16], Error);
    let cases: [Case; 7] = [
        // More capabilities than the receiver named slots for; none named.
        (&all, &[1, 2], Error::OccupiedSlot),
        (&all[..1], &[], Error::OccupiedSlot),
        // The last slot is taken, after two that are free.
        (&all, &[1, 2, TAKEN], Error::OccupiedSlot),
        // A slot named twice, on either side.
        (&all[..2], &[1, 1], Error::BadArgument),
        (
            &[(WEAK, Give::Move), (WEAK, Give::Copy(Rights::READ))],
            &[1, 2],
            Error::BadArgument,
        ),
        // An empty slot sent, after one that could go.
        (
            &[(MAPPED, Give::Move), (5, Give::Move)],
            &[1, 2],
            Error::EmptySlot,
        ),
        (
            &[(MAPPED, Give::Move), (99, Give::Move)],
            &[1, 2],
            Error::InvalidSlot,
        ),
    ];
    for (items, into, error) in cases {
        let mut w = granting();
        let before = w.s.clone();
        assert_eq!(w.send(items, into), Err(error), "{items:?} {into:?}");
        assert_eq!(w.s, before, "{items:?} {into:?}");
    }
    // More than a message carries.
    let mut w = granting();
    w.s.copy(root(OTHER), w.from(5), Rights::READ).unwrap();
    let four = [all[0], all[1], all[2], (5, Give::Move)];
    assert!(four.len() > MAX_MESSAGE_CAPS);
    let before = w.s.clone();
    assert_eq!(w.send(&four, &[1, 2, 3, 5]), Err(Error::BadArgument));
    assert_eq!(w.s, before);
    // Slots named and not needed stay empty.
    assert_eq!(w.send(&all, &[1, 2, 3]), Ok(BADGE));
    w.s.check().unwrap();
}

#[test]
fn a_revoke_in_the_way_refuses_the_send() {
    // The receiver's CNode is being taken back.
    let mut w = granting();
    w.s.retype(S::BOOT_UNTYPED_SLOT, Kind::Untyped, 12, &[root(SPARE)])
        .unwrap();
    let mut blocked = 0;
    for budget in 1..8 {
        let mut x = World {
            s: w.s.clone(),
            sender: w.sender,
            receiver: w.receiver,
            accept: w.accept,
        };
        if x.s.revoke(S::BOOT_UNTYPED_SLOT, budget) != Ok(Progress::Preempted) {
            continue;
        }
        if x.s.cap(x.from(VIA)).ok().flatten().is_none()
            || x.s.cap(x.to(AT)).ok().flatten().is_none()
            || x.s.cap(x.from(WEAK)).ok().flatten().is_none()
        {
            continue;
        }
        let before = x.s.clone();
        for give in [Give::Move, Give::Copy(Rights::READ)] {
            assert_eq!(x.send(&[(WEAK, give)], &[1]), Err(Error::RevokeInProgress));
            assert_eq!(x.s, before);
        }
        blocked += 1;
    }
    assert!(blocked > 0);
    // A capability with a revoke of its own in progress stays where it is.
    let mut w = granting();
    w.s.copy(w.from(OWNED), root(SPARE), Rights::READ).unwrap();
    w.s.copy(w.from(OWNED), root(11), Rights::READ).unwrap();
    assert_eq!(w.s.revoke(w.from(OWNED), 1), Ok(Progress::Preempted));
    let before = w.s.clone();
    assert_eq!(
        w.send(&[(OWNED, Give::Move)], &[1]),
        Err(Error::RevokeInProgress)
    );
    assert_eq!(w.s, before);
}

/// Review finding C3-4: passing something along by giving it away costs
/// no depth; passing copies does, and ends.
#[test]
fn moving_along_a_chain_costs_no_depth_and_copying_does() {
    // Back and forth, far more often than the tree is deep.
    let mut w = granting();
    w.s.mint(
        root(ENDPOINT),
        w.to(5),
        Rights::WRITE.union(Rights::GRANT),
        9,
    )
    .unwrap();
    w.s.copy(root(ENDPOINT), w.from(5), Rights::READ).unwrap();
    for _ in 0..usize::from(MAX_DEPTH) * 2 {
        assert_eq!(w.send(&[(WEAK, Give::Move)], &[1]), Ok(BADGE));
        let (back, at) = (w.to(5), w.from(5));
        let item = [(w.to(1), Give::Move)];
        assert_eq!(
            w.s.send(back, &item, at, &[w.from(WEAK)], Accept::ANY),
            Ok(9)
        );
    }
    w.s.check().unwrap();
    // A copy of a copy of a copy.
    let mut sent = 0;
    loop {
        match w.send(&[(WEAK, Give::Copy(Rights::READ))], &[1]) {
            Ok(_) => {}
            Err(Error::TooDeep) => break,
            Err(e) => panic!("{e:?}"),
        }
        let (back, at) = (w.to(5), w.from(5));
        w.s.delete(w.from(WEAK), BIG).unwrap();
        let item = [(w.to(1), Give::Move)];
        w.s.send(back, &item, at, &[w.from(WEAK)], Accept::ANY)
            .unwrap();
        sent += 1;
        assert!(sent <= usize::from(MAX_DEPTH));
    }
    assert!(sent > 8);
}

/// Review finding C5-1 through an endpoint: the unbound ExecGrant passes
/// only from its owner.
#[test]
fn the_right_to_vouch_for_code_is_not_passed_on_by_one_who_was_handed_it() {
    let mut w = granting();
    let grant = S::exec_grant_slot();
    // Handed to the sender to use.
    w.s.copy(grant, w.from(5), Rights::SHARED).unwrap();
    let before = w.s.clone();
    for give in [Give::Move, Give::Copy(Rights::READ)] {
        assert_eq!(w.send(&[(5, give)], &[1]), Err(Error::NoRights));
        assert_eq!(w.s, before);
    }
    // Its owner passes it, either way.
    w.s.delete(w.from(5), BIG).unwrap();
    w.s.copy_owner(grant, w.from(5), Rights::ALL).unwrap();
    assert_eq!(w.send(&[(5, Give::Copy(Rights::READ))], &[1]), Ok(BADGE));
    assert_eq!(w.send(&[(5, Give::Move)], &[2]), Ok(BADGE));
    w.s.check().unwrap();
}

/// A ticket or a bound grant given away takes with it what ran through
/// it: the receiver controls no mapping in the sender's address space.
#[test]
fn giving_away_what_an_executable_mapping_runs_through_unmaps_it() {
    let mut w = granting();
    w.s.unmap(w.from(MAPPED)).unwrap();
    w.s.seal(root(FRAME)).unwrap();
    w.s.endorse(root(FRAME), S::exec_grant_slot(), w.from(5))
        .unwrap();
    w.s.map(w.from(MAPPED), root(SPACE), Access::Exec, Some(w.from(5)))
        .unwrap();
    assert!(w.s.mapping(w.from(MAPPED)).unwrap().is_some());
    assert_eq!(w.send(&[(5, Give::Move)], &[1]), Ok(BADGE));
    assert_eq!(w.s.mapping(w.from(MAPPED)), Ok(None));
    assert!(w.s.cap(w.to(1)).unwrap().is_some());
    w.s.check().unwrap();
}

/// Review finding C31-4: the slots a cell names are slot addresses, and a
/// CNode reached through a capability gives what that capability allows.
#[test]
fn through_a_cnode_capability_a_transfer_needs_what_move_copy_and_place_need() {
    let own = |index| SlotAddr { via: None, index };
    let far = |index| SlotAddr {
        via: Some(8),
        index,
    };
    for rights in [Rights::READ, Rights::WRITE, rw()] {
        // The sender reaches a second CNode of its own through slot 8, and
        // so does the receiver; the capability there has `rights`.
        let mut w = granting();
        w.s.retype(
            S::BOOT_UNTYPED_SLOT,
            Kind::CNode,
            0,
            &[root(SPARE), root(11)],
        )
        .unwrap();
        let (shelf, tray) = (
            w.s.cap(root(SPARE)).unwrap().unwrap().obj,
            w.s.cap(root(11)).unwrap().unwrap().obj,
        );
        w.s.copy(root(SPARE), w.from(8), rights).unwrap();
        w.s.copy(root(11), w.to(8), rights).unwrap();
        w.s.copy(root(OTHER), slot(shelf, 0), Rights::READ).unwrap();
        let (sender, receiver) = (w.sender, w.receiver);
        let send = |s: &mut S, item: (SlotAddr, Give), into: SlotAddr| {
            let mut next = s.clone();
            let r = next.send_at(
                (sender, own(VIA)),
                &[item],
                (receiver, own(AT)),
                &[into],
                Accept::ANY,
            );
            if r.is_ok() {
                next.check().unwrap();
            } else {
                assert_eq!(next, *s);
            }
            r.map(|_| ())
        };
        let can = |need: Rights| {
            if rights.contains(need) {
                Ok(())
            } else {
                Err(Error::NoRights)
            }
        };
        // Copying out of the far CNode uses what is there: read.
        let copy = (far(0), Give::Copy(Rights::READ));
        assert_eq!(
            send(&mut w.s, copy, own(1)),
            can(Reach::Use.needs()),
            "{rights:?}"
        );
        // Moving out takes it away: read and write.
        let take = (far(0), Give::Move);
        assert_eq!(
            send(&mut w.s, take, own(1)),
            can(Reach::Take.needs()),
            "{rights:?}"
        );
        // Receiving into the far CNode places something there: write.
        let near = (own(WEAK), Give::Copy(Rights::READ));
        assert_eq!(
            send(&mut w.s, near, far(1)),
            can(Reach::Place.needs()),
            "{rights:?}"
        );
        let _ = tray;
    }
}

/// Every send of up to two capabilities from the prepared world, over
/// the rights of both endpoint capabilities: what arrived is what was
/// sent, nobody's rights grew, and nothing else changed.
#[test]
fn every_send_delivers_exactly_what_was_given_or_nothing() {
    let gives = [
        Give::Move,
        Give::Copy(Rights::ALL),
        Give::Copy(Rights::READ),
    ];
    let sources = [MAPPED, OWNED, WEAK, 5];
    let mut options: Vec<Vec<(u16, Give)>> = vec![vec![]];
    for a in sources {
        for g in gives {
            options.push(vec![(a, g)]);
            for b in sources {
                for h in gives {
                    options.push(vec![(a, g), (b, h)]);
                }
            }
        }
    }
    let intos: [&[u16]; 5] = [&[], &[1], &[1, 2], &[1, TAKEN], &[2, 2]];
    let vias = [
        Rights::WRITE,
        Rights::WRITE.union(Rights::GRANT),
        Rights::READ.union(Rights::GRANT),
        Rights::SHARED,
    ];
    let (mut delivered, mut refused, mut unmapped) = (0, 0, 0);
    for via in vias {
        for at in [Rights::READ, Rights::WRITE] {
            for items in &options {
                for into in intos {
                    let mut w = world(via, at);
                    let before = w.s.clone();
                    let cap = |s: &S, r: SlotRef| s.cap(r).ok().flatten();
                    if w.send(items, into).is_err() {
                        assert_eq!(w.s, before);
                        refused += 1;
                        continue;
                    }
                    delivered += 1;
                    w.s.check().unwrap();
                    assert!(via.contains(Rights::WRITE) && at.contains(Rights::READ));
                    assert!(items.is_empty() || via.contains(Rights::GRANT));
                    for (i, (src, give)) in items.iter().enumerate() {
                        let sent: Cap = cap(&before, w.from(*src)).unwrap();
                        let got = cap(&w.s, w.to(into[i])).unwrap();
                        assert_eq!(got.obj, sent.obj);
                        assert_eq!(got.rights.intersect(sent.rights), got.rights);
                        assert_eq!(w.s.mapping(w.to(into[i])), Ok(None));
                        match give {
                            Give::Move => {
                                assert_eq!(got, sent);
                                assert_eq!(cap(&w.s, w.from(*src)), None);
                                if before.mapping(w.from(*src)).unwrap().is_some() {
                                    unmapped += 1;
                                }
                            }
                            Give::Copy(mask) => {
                                assert_eq!(cap(&w.s, w.from(*src)), Some(sent));
                                assert!(!got.rights.contains(Rights::REVOKE));
                                assert_eq!(got.rights.intersect(*mask), got.rights);
                                assert_eq!(w.s.mapping(w.from(*src)), before.mapping(w.from(*src)));
                            }
                        }
                    }
                    // Nothing else moved, on either side or in the root.
                    let sources: Vec<u16> = items.iter().map(|(s, _)| *s).collect();
                    let filled = &into[..items.len()];
                    for index in 0..u16::try_from(CN).unwrap() {
                        if !sources.contains(&index) {
                            assert_eq!(cap(&w.s, w.from(index)), cap(&before, w.from(index)));
                        }
                        if !filled.contains(&index) {
                            assert_eq!(cap(&w.s, w.to(index)), cap(&before, w.to(index)));
                        }
                        assert_eq!(cap(&w.s, root(index)), cap(&before, root(index)));
                    }
                }
            }
        }
    }
    assert!(delivered > 100 && refused > 100 && unmapped > 0);
}

/// Among several cores, giving away a mapped frame capability removes a
/// mapping, and that waits like any other removal.
#[test]
fn giving_away_a_mapped_capability_waits_for_the_other_cores() {
    let w = granting();
    let (from, to) = (w.from(MAPPED), w.to(1));
    let send = |moved| KernelCall::Send {
        via: w.from(VIA),
        src: from,
        moved,
        at: w.to(AT),
        dst: to,
    };
    let mut m = Joined::<20, CN, 2>::new(w.s.clone(), JoinRules::SPEC);
    let touch = JoinStep::Touch {
        core: 1,
        slot: from,
    };
    assert_eq!(m.step(touch), Ok(JoinOutcome::Loaded));
    // A copy removes nothing and waits for nobody.
    let mut copied = m.clone();
    let call = JoinStep::Call {
        core: 0,
        call: send(false),
    };
    assert_eq!(copied.step(call), Ok(JoinOutcome::Done));
    copied.check().unwrap();
    let call = JoinStep::Call {
        core: 0,
        call: send(true),
    };
    assert_eq!(m.step(call), Ok(JoinOutcome::Waiting));
    m.check().unwrap();
    // The receiver has the capability already; the sender's core waits.
    assert!(m.caps().cap(to).unwrap().is_some());
    assert_eq!(m.caps().mapping(to), Ok(None));
    m.step(JoinStep::Serve { core: 1 }).unwrap();
    assert_eq!(m.step(JoinStep::Resume { core: 0 }), Ok(JoinOutcome::Done));
    m.check().unwrap();
}

/// Review finding C42-1: the receiver says what it accepts, and a send
/// with anything else in it is refused whole.
#[test]
fn the_receiver_says_what_it_accepts() {
    let mut w = granting();
    let before = w.s.clone();
    let endpoints = Kinds::NONE.with(Kind::Endpoint);
    let unowned = Accept {
        owner: false,
        ..Accept::ANY
    };
    let only = |kinds| Accept {
        kinds,
        ..Accept::ANY
    };
    // (what the receiver accepts, the item, whether it arrives)
    let cases = [
        (Accept::COPIES, (WEAK, Give::Move), false),
        (Accept::COPIES, (OWNED, Give::Move), false),
        // A copy, but of an endpoint: not without being asked for.
        (Accept::COPIES, (OWNED, Give::Copy(Rights::READ)), false),
        (Accept::COPIES, (MAPPED, Give::Copy(Rights::READ)), true),
        // Given away, but not with the owner's right.
        (unowned, (WEAK, Give::Move), true),
        (unowned, (OWNED, Give::Move), false),
        (unowned, (OWNED, Give::Copy(Rights::ALL)), true),
        // By kind.
        (only(endpoints), (OWNED, Give::Move), true),
        (only(endpoints), (MAPPED, Give::Move), false),
        (only(endpoints), (MAPPED, Give::Copy(Rights::READ)), false),
        (only(Kinds::NONE), (WEAK, Give::Copy(Rights::READ)), false),
        (
            only(Kinds::NONE.with(Kind::Frame)),
            (MAPPED, Give::Move),
            true,
        ),
        (Accept::ANY, (OWNED, Give::Move), true),
    ];
    let mut refused = 0;
    for (accept, item, arrives) in cases {
        w.accept = accept;
        // Something acceptable beside it does not get through alone.
        w.s = before.clone();
        let beside = (5, Give::Copy(Rights::READ));
        w.s.copy(
            root(if item.0 == MAPPED { FRAME } else { OTHER }),
            w.from(5),
            Rights::READ,
        )
        .unwrap();
        let both = w.s.clone();
        let r = w.send(&[beside, item], &[1, 2]);
        if arrives {
            assert_eq!(r, Ok(BADGE), "{accept:?} {item:?}");
        } else {
            assert_eq!(r, Err(Error::NotAccepted), "{accept:?} {item:?}");
            assert_eq!(w.s, both);
            refused += 1;
        }
        w.s = before.clone();
        let r = w.send(&[item], &[1]);
        if arrives {
            assert_eq!(r, Ok(BADGE), "{accept:?} {item:?}");
            let got = w.s.cap(w.to(1)).unwrap().unwrap();
            assert!(accept.kinds.contains(got.kind));
            assert!(accept.owner || !got.rights.contains(Rights::REVOKE));
            w.s.check().unwrap();
        } else {
            assert_eq!(r, Err(Error::NotAccepted), "{accept:?} {item:?}");
            assert_eq!(w.s, before);
        }
    }
    assert_eq!(refused, 7);
    // A copy can become the last capability to its object, and the last
    // one to a CNode is the one that is costly to delete: a receiver of
    // copies does not take it unless it says so.
    w.s = before.clone();
    w.s.copy(root(3), w.from(5), Rights::READ).unwrap();
    let with_cnode = w.s.clone();
    w.accept = Accept::COPIES;
    let item = (5, Give::Copy(Rights::READ));
    assert_eq!(w.send(&[item], &[1]), Err(Error::NotAccepted));
    assert_eq!(w.s, with_cnode);
    w.accept.kinds = w.accept.kinds.with(Kind::CNode);
    assert_eq!(w.send(&[item], &[1]), Ok(BADGE));
    w.s.check().unwrap();
    // What is accepted is no business of a message without capabilities.
    w.s = before.clone();
    w.accept = Accept {
        kinds: Kinds::NONE,
        ..Accept::COPIES
    };
    assert_eq!(w.send(&[], &[]), Ok(BADGE));
}

/// Review finding C42-2: with a CNode both sides reach, no slot is named
/// by both, and every slot received into was empty when the send began.
#[test]
fn a_slot_is_named_once_in_a_send() {
    let mut w = granting();
    // The receiver has its endpoint capability in the sender's CNode too.
    let at = w.from(6);
    w.s.copy(root(ENDPOINT), at, Rights::READ).unwrap();
    let via = w.from(VIA);
    let before = w.s.clone();
    let sender = w.sender;
    let mv = |i: u16| (slot(sender, i), Give::Move);
    let any = Accept::ANY;
    // The slot the first item leaves is not received into, though it is
    // empty by the time the second item goes.
    let into = [w.from(7), w.from(WEAK)];
    assert_eq!(
        w.s.send(via, &[mv(WEAK), mv(OWNED)], at, &into, any),
        Err(Error::BadArgument)
    );
    assert_eq!(w.s, before);
    // Named by the receiver beyond what arrives: still named twice.
    assert_eq!(
        w.s.send(via, &[mv(WEAK)], at, &into, any),
        Err(Error::BadArgument)
    );
    assert_eq!(w.s, before);
    // What the first item delivers is not sent on by the second.
    let into = [w.from(7), w.from(8)];
    assert_eq!(
        w.s.send(via, &[mv(WEAK), mv(7)], at, &into, any),
        Err(Error::BadArgument)
    );
    assert_eq!(w.s, before);
    // A slot that holds something is not received into.
    assert_eq!(
        w.s.send(via, &[mv(WEAK)], at, &[w.from(OWNED)], any),
        Err(Error::OccupiedSlot)
    );
    assert_eq!(w.s, before);
    assert_eq!(
        w.s.send(via, &[mv(WEAK), mv(OWNED)], at, &into, any),
        Ok(BADGE)
    );
    w.s.check().unwrap();
}

/// Review finding C42-3: a page table that is installed is not given
/// away, or the receiver could take the sender's top table out.
#[test]
fn an_installed_page_table_is_not_given_away() {
    let mut w = granting();
    w.s.copy(root(TABLE), w.from(5), rw()).unwrap();
    let before = w.s.clone();
    assert_eq!(w.send(&[(5, Give::Move)], &[1]), Err(Error::AlreadyMapped));
    assert_eq!(w.s, before);
    // A copy is the sender's choice: it keeps its own and can revoke.
    assert_eq!(w.send(&[(5, Give::Copy(rw()))], &[1]), Ok(BADGE));
    // Taken out, it goes.
    w.s = before;
    w.s.unmap(w.from(MAPPED)).unwrap();
    w.s.unmap_table(w.from(5)).unwrap();
    assert_eq!(w.send(&[(5, Give::Move)], &[1]), Ok(BADGE));
    w.s.check().unwrap();
}

#[test]
fn memory_made_at_boot_is_not_given_away_into_a_cnode_made_from_memory() {
    let mut w = granting();
    let before = w.s.clone();
    // Alone, and after an item that could have been delivered.
    for items in [
        vec![(S::BOOT_UNTYPED_SLOT, Give::Move)],
        vec![
            (root(OTHER), Give::Move),
            (S::BOOT_UNTYPED_SLOT, Give::Move),
        ],
    ] {
        let into = [w.to(1), w.to(2)];
        assert_eq!(
            w.s.send(root(ENDPOINT), &items, w.to(AT), &into, Accept::ANY),
            Err(Error::BadArgument)
        );
        assert!(w.s == before);
    }
    // The second item alone is delivered: the refusal was the first's.
    let into = [w.to(1)];
    w.s.send(
        root(ENDPOINT),
        &[(root(OTHER), Give::Move)],
        w.to(AT),
        &into,
        Accept::ANY,
    )
    .unwrap();
    // An owner's copy of the memory capability goes where the original
    // does not.
    w.s.copy_owner(S::BOOT_UNTYPED_SLOT, w.to(2), Rights::ALL)
        .unwrap();
    w.s.check().unwrap();
}
