//! Frames, mappings and sealing, case by case (review findings H1 and H2).
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use columen_model::{
    Access, Error, Kind, ObjId, Progress, Rights, SlotRef, State, FRAME_BITS, MAX_FRAME_BITS,
};

type S = State<20, 16>;
const BIG: u32 = 1_000_000;

fn root(index: u16) -> SlotRef {
    SlotRef {
        cnode: S::ROOT_CNODE,
        index,
    }
}
#[track_caller]
fn ok(r: Result<(), Error>) {
    assert_eq!(r, Ok(()));
}
fn obj_of(s: &S, r: SlotRef) -> ObjId {
    s.cap(r).unwrap().unwrap().obj
}

const FRAME: u16 = 2;
const SPACE: u16 = 3;
const OTHER_SPACE: u16 = 4;
const DEVICE: u16 = 5;
const GRANT: u16 = 6;
/// The page tables of `SPACE`, `OTHER_SPACE` and `DEVICE`.
const TABLES: [u16; 3] = [12, 13, 15];

/// A frame, two address spaces and a DMA domain, each with a page table,
/// and an unbound exec grant.
fn world() -> S {
    let mut s = S::boot_full(20).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    ok(s.retype(u, Kind::Frame, 0, &[root(FRAME)]));
    ok(s.retype(u, Kind::AddressSpace, 0, &[root(SPACE), root(OTHER_SPACE)]));
    ok(s.make_dma_domain(u, S::iommu_control_slot(), root(DEVICE)));
    // The root task's grant, as the kernel handed it over at boot.
    ok(s.move_cap(S::exec_grant_slot(), root(GRANT)));
    // Each space gets its page table; the capabilities stay out of the
    // way in the last slots.
    ok(s.retype(u, Kind::PageTable, 0, &TABLES.map(root)));
    for (table, space) in TABLES.into_iter().zip([SPACE, OTHER_SPACE, DEVICE]) {
        ok(s.map_table(root(table), root(space)));
    }
    s.check().unwrap();
    s
}

#[test]
fn a_mapping_is_recorded_in_its_capability_and_can_be_written_through() {
    let mut s = world();
    let frame = obj_of(&s, root(FRAME));
    assert_eq!(s.store(root(FRAME)), Err(Error::NotMapped));
    ok(s.map(root(FRAME), root(SPACE), Access::Write, None));
    s.check().unwrap();
    let m = s.mapping(root(FRAME)).unwrap().unwrap();
    assert_eq!(
        (m.space, m.access, m.dma),
        (obj_of(&s, root(SPACE)), Access::Write, false)
    );
    ok(s.store(root(FRAME)));
    assert_eq!(s.frame_version(frame), Some(1));
    // One mapping per capability; a second one needs a second capability.
    assert_eq!(
        s.map(root(FRAME), root(OTHER_SPACE), Access::Read, None),
        Err(Error::AlreadyMapped)
    );
    ok(s.copy(root(FRAME), root(7), Rights::READ));
    assert_eq!(s.mapping(root(7)), Ok(None), "a copy starts unmapped");
    ok(s.map(root(7), root(OTHER_SPACE), Access::Read, None));
    assert_eq!(s.store(root(7)), Err(Error::NoRights));
    ok(s.unmap(root(FRAME)));
    assert_eq!(s.unmap(root(FRAME)), Err(Error::NotMapped));
    assert_eq!(s.store(root(FRAME)), Err(Error::NotMapped));
    s.check().unwrap();
}

#[test]
fn mapping_needs_the_rights_and_the_right_kinds() {
    let mut s = world();
    ok(s.copy(root(FRAME), root(7), Rights::READ));
    assert_eq!(
        s.map(root(7), root(SPACE), Access::Write, None),
        Err(Error::NoRights)
    );
    ok(s.copy(root(FRAME), root(8), Rights::WRITE));
    assert_eq!(
        s.map(root(8), root(SPACE), Access::Read, None),
        Err(Error::NoRights),
        "no read right"
    );
    ok(s.copy(root(SPACE), root(9), Rights::READ));
    assert_eq!(
        s.map(root(FRAME), root(9), Access::Read, None),
        Err(Error::NoRights),
        "the address space capability cannot change the space"
    );
    assert_eq!(
        s.map(root(SPACE), root(SPACE), Access::Read, None),
        Err(Error::WrongKind)
    );
    assert_eq!(
        s.map(root(FRAME), root(FRAME), Access::Read, None),
        Err(Error::WrongKind)
    );
    assert_eq!(
        s.map(root(FRAME), root(11), Access::Read, None),
        Err(Error::EmptySlot)
    );
    assert_eq!(s.seal(root(SPACE)), Err(Error::WrongKind));
    assert_eq!(s.seal(root(7)), Err(Error::NoRights));
    s.check().unwrap();
}

/// Review finding H1. Sealing is refused while anything can write the
/// frame, and afterwards nothing can: not through the capability that
/// sealed it, not through an older writable capability, not by a device.
#[test]
fn a_sealed_frame_cannot_be_written_again_by_anyone() {
    let mut s = world();
    let frame = obj_of(&s, root(FRAME));
    // An older capability with every right, held by someone else.
    ok(s.copy(root(FRAME), root(7), Rights::ALL));
    ok(s.copy(root(FRAME), root(8), Rights::ALL));

    ok(s.map(root(7), root(OTHER_SPACE), Access::Write, None));
    assert_eq!(s.seal(root(FRAME)), Err(Error::MappingConflict));
    ok(s.unmap(root(7)));
    ok(s.map(root(8), root(DEVICE), Access::Write, None));
    assert_eq!(
        s.seal(root(FRAME)),
        Err(Error::MappingConflict),
        "a device could still write it"
    );
    ok(s.store(root(8)));
    ok(s.unmap(root(8)));
    assert!(!s.is_sealed(frame));

    // Read-only mappings do not stand in the way.
    ok(s.map(root(8), root(DEVICE), Access::Read, None));
    ok(s.seal(root(FRAME)));
    ok(s.seal(root(FRAME)));
    assert!(s.is_sealed(frame));
    let content = s.frame_version(frame);
    s.check().unwrap();

    for (cap, space) in [(FRAME, SPACE), (7, OTHER_SPACE), (7, DEVICE)] {
        assert_eq!(
            s.map(root(cap), root(space), Access::Write, None),
            Err(Error::Sealed)
        );
    }
    // A new copy with every right is no better.
    ok(s.copy(root(7), root(9), Rights::ALL));
    assert_eq!(
        s.map(root(9), root(SPACE), Access::Write, None),
        Err(Error::Sealed)
    );
    ok(s.map(root(9), root(SPACE), Access::Read, None));
    for cap in [FRAME, 7, 8, 9] {
        assert!(s.store(root(cap)).is_err());
    }
    assert_eq!(s.frame_version(frame), content);
    s.check().unwrap();
}

#[test]
fn sealing_lasts_exactly_as_long_as_the_frame_object() {
    let mut s = world();
    let u = S::BOOT_UNTYPED_SLOT;
    ok(s.retype(u, Kind::Untyped, 13, &[root(7)]));
    ok(s.retype(root(7), Kind::Frame, 0, &[root(8)]));
    let frame = obj_of(&s, root(8));
    ok(s.seal(root(8)));
    ok(s.copy(root(8), root(9), Rights::ALL));
    assert_eq!(s.delete(root(8), BIG), Ok(Progress::Done));
    assert!(s.is_sealed(frame), "a copy still names it");
    // The owner of the memory takes it back; only then is it writable
    // again, as a new object.
    assert_eq!(s.revoke(root(7), BIG), Ok(Progress::Done));
    assert!(!s.is_sealed(frame));
    ok(s.retype(root(7), Kind::Frame, 0, &[root(8)]));
    ok(s.map(root(8), root(SPACE), Access::Write, None));
    ok(s.store(root(8)));
    s.check().unwrap();
}

/// The executable-or-writable rule, over every way of mapping.
#[test]
fn a_frame_is_never_writable_and_executable_at_once() {
    let mut s = world();
    ok(s.bind_grant(root(GRANT), root(SPACE), root(9)));
    ok(s.copy(root(FRAME), root(7), Rights::ALL));
    ok(s.copy(root(FRAME), root(8), Rights::ALL));

    // Writable first: no executable mapping anywhere, not even elsewhere.
    ok(s.map(root(7), root(OTHER_SPACE), Access::Write, None));
    assert_eq!(
        s.map(root(FRAME), root(SPACE), Access::Exec, Some(root(9))),
        Err(Error::MappingConflict)
    );
    ok(s.unmap(root(7)));
    ok(s.map(root(7), root(DEVICE), Access::Write, None));
    assert_eq!(
        s.map(root(FRAME), root(SPACE), Access::Exec, Some(root(9))),
        Err(Error::MappingConflict),
        "a device could rewrite the code"
    );
    ok(s.unmap(root(7)));

    // Executable first: no writable mapping anywhere.
    ok(s.map(root(FRAME), root(SPACE), Access::Exec, Some(root(9))));
    for space in [SPACE, OTHER_SPACE, DEVICE] {
        assert_eq!(
            s.map(root(7), root(space), Access::Write, None),
            Err(Error::MappingConflict)
        );
    }
    ok(s.map(root(7), root(OTHER_SPACE), Access::Read, None));
    s.check().unwrap();
    // A JIT flips back: unmap executable, then write.
    ok(s.unmap(root(FRAME)));
    ok(s.map(root(8), root(SPACE), Access::Write, None));
    ok(s.store(root(8)));
    assert_eq!(
        s.map(root(FRAME), root(DEVICE), Access::Exec, Some(root(9))),
        Err(Error::BadArgument),
        "devices do not execute"
    );
    s.check().unwrap();
}

#[test]
fn executable_mappings_need_a_grant_that_fits() {
    let mut s = world();
    let u = S::BOOT_UNTYPED_SLOT;
    assert_eq!(
        s.map(root(FRAME), root(SPACE), Access::Exec, None),
        Err(Error::NoRights)
    );
    assert_eq!(
        s.map(root(FRAME), root(SPACE), Access::Exec, Some(root(SPACE))),
        Err(Error::WrongKind)
    );
    // The unbound grant (the verifier's) maps nothing by itself: it
    // vouches for sealed frames, and the endorsed capability is what runs.
    assert_eq!(
        s.map(root(FRAME), root(SPACE), Access::Exec, Some(root(GRANT))),
        Err(Error::NoRights)
    );
    assert_eq!(
        s.endorse(root(FRAME), root(GRANT), root(11)),
        Err(Error::NotSealed),
        "not sealed, so nobody could have checked it"
    );
    ok(s.retype(u, Kind::Frame, 0, &[root(7)]));
    ok(s.seal(root(7)));
    assert_eq!(
        s.map(root(7), root(SPACE), Access::Exec, Some(root(GRANT))),
        Err(Error::NoRights),
        "sealed is not yet vouched for"
    );
    ok(s.endorse(root(7), root(GRANT), root(11)));
    let ticket = s.cap(root(11)).unwrap().unwrap();
    assert_eq!(
        (ticket.kind, ticket.rights),
        (Kind::ExecGrant, Rights::READ)
    );
    assert_eq!(ticket.ticket.map(|t| t.0), Some(obj_of(&s, root(7))));
    ok(s.map(root(7), root(SPACE), Access::Exec, Some(root(11))));
    ok(s.unmap(root(7)));
    ok(s.map(root(7), root(OTHER_SPACE), Access::Exec, Some(root(11))));
    ok(s.unmap(root(7)));
    // A ticket is for its frame only, and is not a grant to bind or to
    // endorse with.
    assert_eq!(
        s.map(root(FRAME), root(SPACE), Access::Exec, Some(root(11))),
        Err(Error::NoRights)
    );
    assert_eq!(s.endorse(root(7), root(11), root(8)), Err(Error::NoRights));
    assert_eq!(
        s.bind_grant(root(11), root(SPACE), root(8)),
        Err(Error::NoRights)
    );
    ok(s.delete(root(11), BIG).map(|_| ()));

    // A bound grant (a JIT's) works in its own address space only, there
    // also for frames that are not sealed.
    ok(s.bind_grant(root(GRANT), root(SPACE), root(9)));
    assert_eq!(
        s.bind_grant(root(9), root(OTHER_SPACE), root(8)),
        Err(Error::NoRights),
        "bound once"
    );
    // A copy of a bound grant is bound the same way.
    ok(s.copy(root(9), root(8), Rights::ALL));
    assert_eq!(
        s.cap(root(8)).unwrap().unwrap().bound,
        s.cap(root(9)).unwrap().unwrap().bound
    );
    assert!(s.cap(root(8)).unwrap().unwrap().bound.is_some());
    ok(s.delete(root(8), BIG).map(|_| ()));
    ok(s.map(root(FRAME), root(SPACE), Access::Exec, Some(root(9))));
    ok(s.unmap(root(FRAME)));
    for frame in [FRAME, 7] {
        assert_eq!(
            s.map(root(frame), root(OTHER_SPACE), Access::Exec, Some(root(9))),
            Err(Error::NoRights),
            "a JIT's grant is no use outside its cell"
        );
    }
    s.check().unwrap();
}

/// Review finding H2. Deleting or revoking a capability removes the mapping
/// made through it, for a processor and for a device, without any search.
#[test]
fn deleting_or_revoking_a_capability_removes_its_mapping() {
    let mut s = world();
    ok(s.copy_owner(root(FRAME), root(7), Rights::ALL));
    ok(s.copy(root(7), root(8), Rights::ALL));
    ok(s.copy(root(7), root(9), Rights::ALL));
    ok(s.map(root(8), root(SPACE), Access::Write, None));
    ok(s.map(root(9), root(DEVICE), Access::Write, None));
    assert_eq!(s.seal(root(FRAME)), Err(Error::MappingConflict));
    // The holder of 7 cuts off everything it handed out.
    assert_eq!(s.revoke(root(7), BIG), Ok(Progress::Done));
    s.check().unwrap();
    ok(s.seal(root(FRAME)));

    let mut s = world();
    ok(s.copy(root(FRAME), root(7), Rights::ALL));
    ok(s.map(root(7), root(SPACE), Access::Write, None));
    assert_eq!(s.delete(root(7), BIG), Ok(Progress::Done));
    s.check().unwrap();
    ok(s.seal(root(FRAME)));
}

#[test]
fn a_mapping_moves_with_its_capability() {
    let mut s = world();
    ok(s.map(root(FRAME), root(SPACE), Access::Write, None));
    ok(s.move_cap(root(FRAME), root(7)));
    s.check().unwrap();
    assert!(s.mapping(root(7)).unwrap().is_some());
    ok(s.store(root(7)));
    assert_eq!(s.seal(root(7)), Err(Error::MappingConflict));
}

#[test]
fn a_mapping_in_a_cnode_being_destroyed_still_counts() {
    // The hardware mapping is there until the slot is cleared, so the
    // frame cannot be sealed, and the model admits it can be written.
    let mut s = world();
    let u = S::BOOT_UNTYPED_SLOT;
    ok(s.retype(u, Kind::CNode, 0, &[root(7)]));
    let n = obj_of(&s, root(7));
    let inside = SlotRef { cnode: n, index: 9 };
    ok(s.copy(root(FRAME), inside, Rights::ALL));
    ok(s.map(inside, root(SPACE), Access::Write, None));
    assert_eq!(s.delete(root(7), 3), Ok(Progress::Preempted));
    s.check().unwrap();
    assert_eq!(s.cap(inside), Err(Error::InvalidSlot));
    ok(s.store(inside));
    assert_eq!(s.seal(root(FRAME)), Err(Error::MappingConflict));
    assert_eq!(s.delete(root(7), BIG), Ok(Progress::Done));
    assert!(s.store(inside).is_err());
    ok(s.seal(root(FRAME)));
    s.check().unwrap();
}

#[test]
fn a_mapping_into_a_destroyed_address_space_is_dead_but_still_counted() {
    let mut s = world();
    ok(s.map(root(FRAME), root(SPACE), Access::Write, None));
    assert_eq!(s.delete(root(SPACE), BIG), Ok(Progress::Done));
    s.check().unwrap();
    // Nothing can be written through it, even if the table entry is used
    // again for a new address space.
    assert_eq!(s.store(root(FRAME)), Err(Error::NotMapped));
    ok(s.retype(S::BOOT_UNTYPED_SLOT, Kind::AddressSpace, 0, &[root(SPACE)]));
    assert_eq!(s.store(root(FRAME)), Err(Error::NotMapped));
    // The count errs on the side of refusing until the holder unmaps.
    assert_eq!(s.seal(root(FRAME)), Err(Error::MappingConflict));
    ok(s.unmap(root(FRAME)));
    ok(s.seal(root(FRAME)));
    s.check().unwrap();
}

#[test]
fn a_grant_bound_to_a_destroyed_address_space_is_no_use() {
    let mut s = world();
    ok(s.bind_grant(root(GRANT), root(SPACE), root(9)));
    assert_eq!(s.delete(root(SPACE), BIG), Ok(Progress::Done));
    ok(s.retype(S::BOOT_UNTYPED_SLOT, Kind::AddressSpace, 0, &[root(SPACE)]));
    ok(s.map_table(root(TABLES[0]), root(SPACE)));
    assert_eq!(
        s.map(root(FRAME), root(SPACE), Access::Exec, Some(root(9))),
        Err(Error::NoRights)
    );
    s.check().unwrap();
}

/// Review finding C4-1. A cell that has nothing but untyped memory of its
/// own cannot make itself the right to run code, nor a DMA domain.
#[test]
fn control_objects_cannot_be_made_from_untyped_memory() {
    let mut s = world();
    let u = S::BOOT_UNTYPED_SLOT;
    for kind in [Kind::ExecGrant, Kind::IommuControl, Kind::DmaDomain] {
        assert_eq!(s.retype(u, kind, 0, &[root(7)]), Err(Error::WrongKind));
    }
    // The reviewer's path: own frame, sealed, and no grant to run it with.
    ok(s.retype(u, Kind::Frame, 0, &[root(7)]));
    ok(s.seal(root(7)));
    assert_eq!(
        s.map(root(7), root(SPACE), Access::Exec, None),
        Err(Error::NoRights)
    );
    // A DMA domain needs the control capability, with the write right.
    ok(s.copy(S::iommu_control_slot(), root(8), Rights::READ));
    assert_eq!(s.make_dma_domain(u, root(8), root(9)), Err(Error::NoRights));
    assert_eq!(
        s.make_dma_domain(u, root(GRANT), root(9)),
        Err(Error::WrongKind)
    );
    ok(s.make_dma_domain(u, S::iommu_control_slot(), root(9)));
    s.check().unwrap();
    // The plain boot state has no control capabilities at all.
    let mut bare = S::boot(20).unwrap();
    assert!(!bare.holds(S::exec_grant_slot()));
    assert_eq!(
        bare.make_dma_domain(u, S::iommu_control_slot(), root(2)),
        Err(Error::EmptySlot)
    );
}

/// Review finding C4-2. Binding makes a new capability; it does not change
/// the grant that others hold, and whoever was only handed a grant cannot
/// bind it.
#[test]
fn binding_a_grant_changes_nobody_elses_grant() {
    let mut s = world();
    let u = S::BOOT_UNTYPED_SLOT;
    // The verifier is handed the grant, with every right a plain copy can
    // carry. An attacker holds a copy of that.
    ok(s.copy(root(GRANT), root(7), Rights::ALL));
    assert_eq!(
        s.bind_grant(root(7), root(OTHER_SPACE), root(8)),
        Err(Error::NoRights),
        "a grant handed over for use cannot be bound"
    );
    // The root task binds one for a JIT cell.
    ok(s.bind_grant(root(GRANT), root(OTHER_SPACE), root(8)));
    // The verifier's grant still vouches for signed code, to run anywhere.
    ok(s.retype(u, Kind::Frame, 0, &[root(9)]));
    ok(s.seal(root(9)));
    ok(s.endorse(root(9), root(7), root(11)));
    ok(s.map(root(9), root(SPACE), Access::Exec, Some(root(11))));
    ok(s.unmap(root(9)));
    assert_eq!(s.cap(root(7)).unwrap().unwrap().bound, None);
    assert_eq!(s.cap(root(GRANT)).unwrap().unwrap().bound, None);
    // And still refuses code nobody checked, where the bound one allows it
    // only in its own address space.
    assert_eq!(
        s.map(root(FRAME), root(OTHER_SPACE), Access::Exec, Some(root(7))),
        Err(Error::NoRights)
    );
    assert_eq!(
        s.map(root(FRAME), root(SPACE), Access::Exec, Some(root(8))),
        Err(Error::NoRights)
    );
    ok(s.map(root(FRAME), root(OTHER_SPACE), Access::Exec, Some(root(8))));
    // The bound grant is a child of the root task's: revoking takes it back.
    assert_eq!(s.revoke(root(GRANT), BIG), Ok(Progress::Done));
    assert!(!s.holds(root(8)));
    assert!(!s.holds(root(7)));
    s.check().unwrap();
}

/// Review finding C4-3. Sealing is for good and for everyone, so it is the
/// owner's to do: a peer the frame was shared with for writing cannot.
#[test]
fn only_the_owner_can_seal() {
    let mut s = world();
    ok(s.copy(root(FRAME), root(7), Rights::ALL));
    assert_eq!(s.seal(root(7)), Err(Error::NoRights));
    ok(s.map(root(FRAME), root(SPACE), Access::Write, None));
    ok(s.unmap(root(FRAME)));
    ok(s.map(root(FRAME), root(SPACE), Access::Write, None));
    ok(s.unmap(root(FRAME)));
    // A co-owner, made on purpose, can.
    ok(s.copy_owner(root(FRAME), root(8), Rights::ALL));
    ok(s.seal(root(8)));
    s.check().unwrap();
}

/// Review findings C5-1 and C6-1. The right to vouch for code does not
/// spread: the verifier cannot pass its grant on, and a cell that seals its
/// own frame has nothing to run it with. What the verifier hands out is a
/// ticket for one frame. A capability to the frame alone stays data, and
/// taking the grant back takes every ticket back.
#[test]
fn only_what_the_verifier_endorsed_runs() {
    let mut s = world();
    let u = S::BOOT_UNTYPED_SLOT;
    // The root task hands the verifier the grant: a plain copy.
    ok(s.copy(root(GRANT), root(7), Rights::ALL));
    // The verifier cannot hand it on, in any way.
    assert_eq!(s.copy(root(7), root(8), Rights::READ), Err(Error::NoRights));
    assert_eq!(
        s.copy_owner(root(7), root(8), Rights::ALL),
        Err(Error::NoRights)
    );
    // A cell seals its own frame. It is the owner, so it can; it still
    // cannot run it: not with nothing, not with the frame as its own
    // grant, not with a grant bound elsewhere.
    ok(s.retype(u, Kind::Frame, 0, &[root(8)]));
    ok(s.seal(root(8)));
    assert_eq!(
        s.map(root(8), root(SPACE), Access::Exec, None),
        Err(Error::NoRights)
    );
    assert_eq!(
        s.map(root(8), root(SPACE), Access::Exec, Some(root(8))),
        Err(Error::WrongKind)
    );
    // A bound grant cannot vouch for anything.
    ok(s.bind_grant(root(GRANT), root(OTHER_SPACE), root(9)));
    assert_eq!(s.endorse(root(8), root(9), root(11)), Err(Error::NoRights));
    assert_eq!(
        s.map(root(8), root(SPACE), Access::Exec, Some(root(9))),
        Err(Error::NoRights)
    );
    ok(s.delete(root(9), BIG).map(|_| ()));
    // Nor can a grant capability that lacks the read right.
    ok(s.copy(root(GRANT), root(9), Rights::WRITE));
    assert_eq!(s.endorse(root(8), root(9), root(11)), Err(Error::NoRights));
    ok(s.delete(root(9), BIG).map(|_| ()));
    // The verifier endorses it. The ticket can be copied by anyone.
    ok(s.endorse(root(8), root(7), root(9)));
    ok(s.copy(root(9), root(11), Rights::ALL));
    assert_eq!(
        s.cap(root(11)).unwrap().unwrap().ticket,
        s.cap(root(9)).unwrap().unwrap().ticket
    );
    ok(s.delete(root(9), BIG).map(|_| ()));
    // A read-only share of the frame is data: it runs only with a ticket.
    ok(s.copy(root(8), root(9), Rights::READ));
    assert_eq!(
        s.map(root(9), root(OTHER_SPACE), Access::Exec, None),
        Err(Error::NoRights)
    );
    ok(s.map(root(9), root(OTHER_SPACE), Access::Exec, Some(root(11))));
    ok(s.unmap(root(9)));
    // The root task takes the grant back: the verifier's copy and every
    // ticket go, and the frame no longer loads anywhere.
    assert_eq!(s.revoke(root(GRANT), BIG), Ok(Progress::Done));
    assert!(!s.holds(root(7)) && !s.holds(root(11)));
    assert!(s.holds(root(9)));
    assert_eq!(
        s.map(root(9), root(OTHER_SPACE), Access::Exec, None),
        Err(Error::NoRights)
    );
    s.check().unwrap();
}

/// A ticket names one frame object. When that frame is gone and its
/// memory is a frame again, the ticket is for nothing.
#[test]
fn a_ticket_does_not_outlive_its_frame() {
    let mut s = world();
    let u = S::BOOT_UNTYPED_SLOT;
    ok(s.retype(u, Kind::Untyped, 14, &[root(7)]));
    ok(s.retype(root(7), Kind::Frame, 0, &[root(8)]));
    ok(s.seal(root(8)));
    ok(s.endorse(root(8), root(GRANT), root(9)));
    let old = obj_of(&s, root(8));
    ok(s.delete(root(8), BIG).map(|_| ()));
    s.check().unwrap();
    ok(s.retype(root(7), Kind::Frame, 0, &[root(8)]));
    assert_eq!(
        obj_of(&s, root(8)),
        old,
        "the test needs the same object number"
    );
    ok(s.seal(root(8)));
    assert_eq!(
        s.map(root(8), root(SPACE), Access::Exec, Some(root(9))),
        Err(Error::NoRights)
    );
    s.check().unwrap();
}

/// Review finding C5-2. Generated code is run by whoever can write it. A
/// cell that only has a read share of someone's frame cannot map it
/// executable and so keep the writer out of its own frame.
#[test]
fn a_reader_cannot_lock_the_writer_out_by_running_the_frame() {
    let mut s = world();
    ok(s.bind_grant(root(GRANT), root(OTHER_SPACE), root(9)));
    ok(s.copy(root(FRAME), root(7), Rights::READ));
    assert_eq!(
        s.map(root(7), root(OTHER_SPACE), Access::Exec, Some(root(9))),
        Err(Error::NoRights)
    );
    ok(s.map(root(FRAME), root(SPACE), Access::Write, None));
    ok(s.unmap(root(FRAME)));
    // With the write right it can, as a JIT does with its own code.
    ok(s.copy(root(FRAME), root(8), Rights::ALL));
    ok(s.map(root(8), root(OTHER_SPACE), Access::Exec, Some(root(9))));
    s.check().unwrap();
}

/// Review finding C7-1. An executable mapping lasts only as long as the
/// ticket or bound grant that allowed it: taking the grant back unloads
/// the code, it does not just stop it being loaded again.
#[test]
fn withdrawing_a_ticket_unmaps_what_it_allowed() {
    let mut s = world();
    let u = S::BOOT_UNTYPED_SLOT;
    ok(s.retype(u, Kind::Frame, 0, &[root(7)]));
    ok(s.seal(root(7)));
    ok(s.endorse(root(7), root(GRANT), root(8)));
    ok(s.map(root(7), root(SPACE), Access::Exec, Some(root(8))));
    // One mapping per ticket; a second mapping takes a copy of it.
    ok(s.copy(root(7), root(9), Rights::READ));
    assert_eq!(
        s.map(root(9), root(OTHER_SPACE), Access::Exec, Some(root(8))),
        Err(Error::AlreadyMapped)
    );
    ok(s.copy(root(8), root(11), Rights::ALL));
    ok(s.map(root(9), root(OTHER_SPACE), Access::Exec, Some(root(11))));
    s.check().unwrap();
    // Unmapping frees the ticket for another mapping.
    ok(s.unmap(root(9)));
    ok(s.map(root(9), root(OTHER_SPACE), Access::Exec, Some(root(11))));
    // Deleting one ticket removes its mapping and no other.
    ok(s.delete(root(11), BIG).map(|_| ()));
    assert_eq!(s.mapping(root(9)), Ok(None));
    assert!(s.mapping(root(7)).unwrap().is_some());
    s.check().unwrap();
    // Moving either end keeps them tied.
    ok(s.move_cap(root(8), root(11)));
    ok(s.move_cap(root(7), root(8)));
    s.check().unwrap();
    // The root task takes the grant back: the code is unloaded.
    assert_eq!(s.revoke(root(GRANT), BIG), Ok(Progress::Done));
    assert!(!s.holds(root(11)));
    assert_eq!(s.mapping(root(8)), Ok(None));
    s.check().unwrap();
}

/// The same for generated code: when a cell's bound grant goes, so does
/// what it had mapped executable, and the frame can be written again.
#[test]
fn withdrawing_a_bound_grant_unmaps_generated_code() {
    let mut s = world();
    ok(s.bind_grant(root(GRANT), root(SPACE), root(9)));
    ok(s.map(root(FRAME), root(SPACE), Access::Exec, Some(root(9))));
    ok(s.copy(root(FRAME), root(7), Rights::ALL));
    assert_eq!(
        s.map(root(7), root(SPACE), Access::Write, None),
        Err(Error::MappingConflict)
    );
    assert_eq!(s.revoke(root(GRANT), BIG), Ok(Progress::Done));
    assert_eq!(s.mapping(root(FRAME)), Ok(None));
    ok(s.map(root(7), root(SPACE), Access::Write, None));
    s.check().unwrap();
    // And the other way round: deleting the frame capability frees the
    // grant for another mapping.
    ok(s.bind_grant(root(GRANT), root(OTHER_SPACE), root(9)));
    ok(s.unmap(root(7)));
    ok(s.map(root(7), root(OTHER_SPACE), Access::Exec, Some(root(9))));
    ok(s.delete(root(7), BIG).map(|_| ()));
    ok(s.map(root(FRAME), root(OTHER_SPACE), Access::Exec, Some(root(9))));
    s.check().unwrap();
}

/// Review finding C8-1: a frame can be any power of two from one page
/// up to one large page, so a program segment is a few frames, each with
/// one seal, one ticket and one executable mapping, not one of each per
/// page. Review finding C17-1: everything `retype` makes is zeroed in
/// that call, so one call makes at most one large page's worth.
#[test]
fn a_large_frame_is_one_frame_with_one_seal_and_one_ticket() {
    let mut s = S::boot_full(24).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    // One large page of program text.
    ok(s.retype(u, Kind::Frame, MAX_FRAME_BITS, &[root(FRAME)]));
    ok(s.retype(u, Kind::AddressSpace, 0, &[root(SPACE)]));
    ok(s.retype(u, Kind::PageTable, 0, &[root(TABLES[0])]));
    ok(s.map_table(root(TABLES[0]), root(SPACE)));
    ok(s.seal(root(FRAME)));
    ok(s.endorse(root(FRAME), S::exec_grant_slot(), root(GRANT)));
    ok(s.map(root(FRAME), root(SPACE), Access::Exec, Some(root(GRANT))));
    s.check().unwrap();
    // The smallest frame by default, and no size outside the range.
    ok(s.retype(u, Kind::Frame, 0, &[root(7)]));
    ok(s.retype(u, Kind::Frame, FRAME_BITS, &[root(8)]));
    for bad in [1, FRAME_BITS - 1, MAX_FRAME_BITS + 1, 38, u8::MAX] {
        assert_eq!(
            s.retype(u, Kind::Frame, bad, &[root(9)]),
            Err(Error::BadArgument)
        );
    }
    // No other fixed-size kind takes a size.
    assert_eq!(
        s.retype(u, Kind::Endpoint, FRAME_BITS, &[root(9)]),
        Err(Error::BadArgument)
    );
    // One call zeroes at most one large page: two halves fit, two large
    // pages do not, and nothing was made by the refused call.
    let both = [root(OTHER_SPACE), root(DEVICE)];
    let before = s.clone();
    assert_eq!(
        s.retype(u, Kind::Frame, MAX_FRAME_BITS, &both),
        Err(Error::BadArgument)
    );
    assert!(s == before);
    ok(s.retype(u, Kind::Frame, MAX_FRAME_BITS - 1, &both));
    // Untyped memory is not zeroed, so cutting it up has no such bound.
    ok(s.retype(u, Kind::Untyped, 22, &[root(9)]));
    s.check().unwrap();
}

#[test]
fn a_page_table_is_made_zeroed_and_is_never_a_frame() {
    // Review finding C18-1: translation tables are objects that `retype`
    // makes, and their holder can never reach their contents.
    const TABLE: u16 = 7;
    let mut s = world();
    let u = S::BOOT_UNTYPED_SLOT;
    ok(s.retype(u, Kind::PageTable, 0, &[root(TABLE)]));
    s.check().unwrap();
    let before = s.clone();
    for access in [Access::Read, Access::Write, Access::Exec] {
        for space in [SPACE, DEVICE] {
            assert_eq!(
                s.map(root(TABLE), root(space), access, Some(root(GRANT))),
                Err(Error::WrongKind)
            );
        }
        // Nor does it stand for an address space.
        assert_eq!(
            s.map(root(FRAME), root(TABLE), access, None),
            Err(Error::WrongKind)
        );
    }
    assert_eq!(s.seal(root(TABLE)), Err(Error::WrongKind));
    assert_eq!(
        s.endorse(root(TABLE), root(GRANT), root(8)),
        Err(Error::WrongKind)
    );
    assert_eq!(
        s.bind_grant(root(GRANT), root(TABLE), root(8)),
        Err(Error::WrongKind)
    );
    assert_eq!(s.store(root(TABLE)), Err(Error::NotMapped));
    assert!(s == before);
    // It is an ordinary object otherwise: deleting its capability frees it.
    ok(s.delete(root(TABLE), BIG).map(|_| ()));
    s.check().unwrap();
}

/// Kernel spec §3.6: `map` never makes a table, only an empty table is
/// installed, and in one place.
#[test]
fn a_mapping_needs_a_table_and_a_table_is_installed_empty_in_one_place() {
    const NEW: u16 = 7;
    let mut s = world();
    let u = S::BOOT_UNTYPED_SLOT;
    let table = obj_of(&s, root(TABLES[0]));
    assert_eq!(s.table_of(obj_of(&s, root(SPACE))), Some(table));
    assert_eq!(s.table_entries(table), Some(0));
    assert_eq!(s.table_entries(obj_of(&s, root(FRAME))), None);

    // A space with no table maps nothing, whatever the access.
    ok(s.retype(u, Kind::AddressSpace, 0, &[root(NEW)]));
    let before = s.clone();
    for access in [Access::Read, Access::Write] {
        assert_eq!(
            s.map(root(FRAME), root(NEW), access, None),
            Err(Error::NotConfigured)
        );
    }
    assert!(s == before);
    // Installed tables stay where they are, and a space has one.
    assert_eq!(
        s.map_table(root(TABLES[0]), root(NEW)),
        Err(Error::AlreadyMapped)
    );
    ok(s.retype(u, Kind::PageTable, 0, &[root(8)]));
    assert_eq!(s.map_table(root(8), root(SPACE)), Err(Error::AlreadyMapped));
    // Both capabilities need the write right, and both must be what
    // they stand for.
    ok(s.copy(root(8), root(9), Rights::READ));
    ok(s.copy(root(NEW), root(10), Rights::READ));
    assert_eq!(s.map_table(root(9), root(NEW)), Err(Error::NoRights));
    assert_eq!(s.map_table(root(8), root(10)), Err(Error::NoRights));
    assert_eq!(s.map_table(root(FRAME), root(NEW)), Err(Error::WrongKind));
    assert_eq!(s.map_table(root(8), root(FRAME)), Err(Error::WrongKind));
    assert_eq!(s.map_table(root(8), root(8)), Err(Error::WrongKind));
    assert_eq!(s.unmap_table(root(8)), Err(Error::NotMapped));
    assert_eq!(s.unmap_table(root(NEW)), Err(Error::WrongKind));
    ok(s.delete(root(9), BIG).map(|_| ()));
    ok(s.delete(root(10), BIG).map(|_| ()));
    ok(s.delete(root(8), BIG).map(|_| ()));
    s.check().unwrap();

    // A table that holds an entry stays in: unmap what is in it first.
    ok(s.map(root(FRAME), root(SPACE), Access::Write, None));
    assert_eq!(s.table_entries(table), Some(1));
    assert_eq!(s.mapping(root(FRAME)).unwrap().unwrap().table, table);
    assert_eq!(s.unmap_table(root(TABLES[0])), Err(Error::NotEmpty));
    ok(s.copy(root(TABLES[0]), root(9), Rights::READ));
    assert_eq!(s.unmap_table(root(9)), Err(Error::NoRights));
    ok(s.unmap(root(FRAME)));
    assert_eq!(s.unmap_table(root(9)), Err(Error::NoRights));
    ok(s.unmap_table(root(TABLES[0])));
    assert_eq!(s.unmap_table(root(TABLES[0])), Err(Error::NotMapped));
    assert_eq!(
        s.map(root(FRAME), root(SPACE), Access::Read, None),
        Err(Error::NotConfigured)
    );
    // Taken out empty, it goes in anywhere, a DMA domain included.
    ok(s.map_table(root(TABLES[0]), root(NEW)));
    ok(s.map(root(FRAME), root(NEW), Access::Write, None));
    assert_eq!(s.store(root(FRAME)), Ok(()));
    s.check().unwrap();
}

/// Kernel spec §3.6: deleting the last capability to a table cannot be
/// refused, so the table comes out as it is. What was mapped through it
/// leads nowhere, is still counted, and never touches a later table.
#[test]
fn deleting_a_table_cuts_off_what_was_mapped_through_it() {
    let mut s = world();
    let u = S::BOOT_UNTYPED_SLOT;
    let old = obj_of(&s, root(TABLES[0]));
    ok(s.map(root(FRAME), root(SPACE), Access::Write, None));
    ok(s.store(root(FRAME)));
    ok(s.delete(root(TABLES[0]), BIG).map(|_| ()));
    s.check().unwrap();
    assert_eq!(s.table_of(obj_of(&s, root(SPACE))), None);
    assert_eq!(s.store(root(FRAME)), Err(Error::NotMapped));
    // The count errs on the side of refusing until the holder unmaps.
    assert_eq!(s.seal(root(FRAME)), Err(Error::MappingConflict));
    assert_eq!(
        s.map(root(FRAME), root(SPACE), Access::Read, None),
        Err(Error::AlreadyMapped)
    );
    // A new table made from the same memory is another table: the old
    // record is not one of its entries, and removing the old record
    // takes nothing from it (review findings C19-2 and C19-5).
    ok(s.retype(u, Kind::PageTable, 0, &[root(TABLES[0])]));
    let new = obj_of(&s, root(TABLES[0]));
    assert_eq!(new, old, "the test needs the object entry to be reused");
    ok(s.map_table(root(TABLES[0]), root(SPACE)));
    assert_eq!(s.store(root(FRAME)), Err(Error::NotMapped));
    ok(s.copy(root(FRAME), root(7), Rights::READ));
    ok(s.map(root(7), root(SPACE), Access::Read, None));
    assert_eq!(s.table_entries(new), Some(1));
    s.check().unwrap();
    ok(s.unmap(root(FRAME)));
    assert_eq!(s.table_entries(new), Some(1));
    ok(s.seal(root(FRAME)));
    s.check().unwrap();
}

/// Two levels of tables (kernel spec §3.6): a table goes into the top
/// table of a space, never deeper; an address one level down is the
/// lower table its entry falls in; and whatever cuts the upper level off
/// leaves the lower one out, with what it holds.
#[test]
fn a_table_goes_one_level_down_and_comes_out_with_the_level_above() {
    let mut s = world();
    let u = S::BOOT_UNTYPED_SLOT;
    let space = obj_of(&s, root(SPACE));
    let top = obj_of(&s, root(TABLES[0]));
    ok(s.retype(u, Kind::PageTable, 0, &[root(8), root(9)]));
    let (lower, spare) = (obj_of(&s, root(8)), obj_of(&s, root(9)));
    ok(s.copy(root(FRAME), root(10), Rights::READ.union(Rights::WRITE)));

    // One level down in a space that has a top table, with the rights
    // a top table needs, and in one place.
    ok(s.retype(u, Kind::AddressSpace, 0, &[root(7)]));
    assert_eq!(
        s.map_lower_table(root(8), root(7)),
        Err(Error::NotConfigured)
    );
    ok(s.copy(root(SPACE), root(11), Rights::READ));
    assert_eq!(s.map_lower_table(root(8), root(11)), Err(Error::NoRights));
    ok(s.delete(root(11), BIG).map(|_| ()));
    assert_eq!(
        s.map_lower_table(root(8), root(TABLES[0])),
        Err(Error::WrongKind)
    );
    ok(s.map_lower_table(root(8), root(SPACE)));
    assert_eq!(s.table_parent(lower), Some(top));
    assert_eq!(s.table_children(top), Some(1));
    assert_eq!(
        s.map_lower_table(root(8), root(OTHER_SPACE)),
        Err(Error::AlreadyMapped)
    );
    assert_eq!(s.map_table(root(8), root(7)), Err(Error::AlreadyMapped));
    // A top table is not also a lower one.
    assert_eq!(
        s.map_lower_table(root(TABLES[1]), root(SPACE)),
        Err(Error::AlreadyMapped)
    );
    s.check().unwrap();

    // An address one level down needs its table, in this space.
    let before = s.clone();
    assert_eq!(
        s.map_at(root(FRAME), root(SPACE), Some(spare), Access::Write, None),
        Err(Error::NotConfigured)
    );
    assert_eq!(
        s.map_at(
            root(FRAME),
            root(OTHER_SPACE),
            Some(lower),
            Access::Write,
            None
        ),
        Err(Error::NotConfigured)
    );
    assert_eq!(
        s.map_at(root(FRAME), root(SPACE), Some(space), Access::Write, None),
        Err(Error::NotConfigured)
    );
    assert!(s == before);
    ok(s.map_at(root(FRAME), root(SPACE), Some(lower), Access::Write, None));
    assert_eq!(s.mapping(root(FRAME)).unwrap().unwrap().table, lower);
    assert_eq!(
        (s.table_entries(lower), s.table_entries(top)),
        (Some(1), Some(0))
    );
    ok(s.store(root(FRAME)));
    // The top table holds entries of its own beside the lower table.
    ok(s.map(root(10), root(SPACE), Access::Write, None));
    assert_eq!(s.table_entries(top), Some(1));
    ok(s.unmap(root(10)));
    s.check().unwrap();

    // Neither comes out while something is in it.
    assert_eq!(s.unmap_table(root(TABLES[0])), Err(Error::NotEmpty));
    assert_eq!(s.unmap_table(root(8)), Err(Error::NotEmpty));

    // Deleting the top table cannot be refused. The lower one is then
    // installed nowhere, and what was mapped through it leads nowhere
    // but still counts.
    ok(s.delete(root(TABLES[0]), BIG).map(|_| ()));
    s.check().unwrap();
    assert_eq!(s.table_of(space), None);
    assert_eq!(s.table_parent(lower), None);
    assert_eq!(s.table_entries(lower), Some(1));
    assert_eq!(s.store(root(FRAME)), Err(Error::NotMapped));
    assert_eq!(s.seal(root(FRAME)), Err(Error::MappingConflict));
    assert_eq!(s.unmap_table(root(8)), Err(Error::NotMapped));
    // It goes in again only empty, as a top table or a lower one.
    assert_eq!(s.map_table(root(8), root(SPACE)), Err(Error::NotEmpty));
    assert_eq!(
        s.map_lower_table(root(8), root(OTHER_SPACE)),
        Err(Error::NotEmpty)
    );
    ok(s.unmap(root(FRAME)));
    ok(s.map_table(root(8), root(SPACE)));
    ok(s.map_lower_table(root(9), root(SPACE)));
    s.check().unwrap();

    // Destroying the space leaves its top table out with the lower one
    // still in it; that top table goes in nowhere until it is empty.
    ok(s.map_at(root(FRAME), root(SPACE), Some(spare), Access::Read, None));
    ok(s.delete(root(SPACE), BIG).map(|_| ()));
    s.check().unwrap();
    assert_eq!(s.table_parent(lower), None);
    assert_eq!(s.table_parent(spare), Some(lower));
    assert_eq!(
        s.map_table(root(8), root(OTHER_SPACE)),
        Err(Error::AlreadyMapped)
    );
    ok(s.unmap_table(root(TABLES[1])));
    assert_eq!(
        s.map_table(root(8), root(OTHER_SPACE)),
        Err(Error::NotEmpty)
    );
    assert_eq!(s.unmap_table(root(9)), Err(Error::NotEmpty));
    ok(s.unmap(root(FRAME)));
    ok(s.unmap_table(root(9)));
    ok(s.map_table(root(8), root(OTHER_SPACE)));
    ok(s.map(root(FRAME), root(OTHER_SPACE), Access::Write, None));
    ok(s.store(root(FRAME)));
    s.check().unwrap();
}

/// A table whose address space was destroyed is out, with its entries:
/// it is installed again only when each has been removed.
#[test]
fn a_table_of_a_destroyed_space_is_emptied_before_it_is_used_again() {
    let mut s = world();
    let table = obj_of(&s, root(TABLES[0]));
    ok(s.map(root(FRAME), root(SPACE), Access::Write, None));
    ok(s.delete(root(SPACE), BIG).map(|_| ()));
    s.check().unwrap();
    assert_eq!(s.table_entries(table), Some(1));
    assert_eq!(s.unmap_table(root(TABLES[0])), Err(Error::NotMapped));
    ok(s.retype(S::BOOT_UNTYPED_SLOT, Kind::AddressSpace, 0, &[root(SPACE)]));
    // Installed as it is, the old entry would be a translation of the
    // new address space that nobody asked for.
    assert_eq!(
        s.map_table(root(TABLES[0]), root(SPACE)),
        Err(Error::NotEmpty)
    );
    assert_eq!(s.store(root(FRAME)), Err(Error::NotMapped));
    ok(s.unmap(root(FRAME)));
    assert_eq!(s.table_entries(table), Some(0));
    ok(s.map_table(root(TABLES[0]), root(SPACE)));
    ok(s.map(root(FRAME), root(SPACE), Access::Write, None));
    ok(s.store(root(FRAME)));
    s.check().unwrap();
}

/// A frame of device memory has no header, so a revoke through a
/// capability to it is counted on the device untyped object it came
/// from: while it runs nothing is derived from any frame of that region
/// and nothing more is made from it. Ordinary memory goes on.
#[test]
fn a_revoke_of_a_device_frame_stops_its_whole_region() {
    let mut s = S::boot_with_device(20, 16).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    let dev = S::device_untyped_slot();
    ok(s.retype(dev, Kind::Frame, 0, &[root(7)]));
    ok(s.retype(dev, Kind::Frame, 0, &[root(9)]));
    ok(s.retype(u, Kind::Frame, 0, &[root(FRAME)]));
    ok(s.copy(root(7), root(10), Rights::READ));
    ok(s.copy(root(7), root(11), Rights::READ));
    assert_eq!(s.revoke(root(7), 1), Ok(Progress::Preempted));
    s.check().unwrap();
    assert_eq!(s.is_blocked(dev), Ok(true));
    assert_eq!(s.is_blocked(root(9)), Ok(true));
    let before = s.clone();
    assert_eq!(
        s.copy(root(9), root(12), Rights::READ),
        Err(Error::RevokeInProgress)
    );
    assert_eq!(
        s.retype(dev, Kind::Frame, 0, &[root(12)]),
        Err(Error::RevokeInProgress)
    );
    assert!(s == before);
    ok(s.copy(root(FRAME), root(12), Rights::READ));
    assert_eq!(s.revoke(root(7), BIG), Ok(Progress::Done));
    s.check().unwrap();
    assert_eq!(s.is_blocked(dev), Ok(false));
    ok(s.copy(root(9), root(3), Rights::READ));
    ok(s.retype(dev, Kind::Frame, 0, &[root(10)]));
    // The frame under revoke goes with the count still right.
    ok(s.copy(root(7), root(11), Rights::READ));
    ok(s.copy(root(7), root(4), Rights::READ));
    assert_eq!(s.revoke(root(7), 1), Ok(Progress::Preempted));
    assert_eq!(s.is_blocked(dev), Ok(true));
    assert_eq!(s.delete(root(7), BIG), Ok(Progress::Done));
    assert_eq!(s.is_blocked(dev), Ok(false));
    s.check().unwrap();
}

/// Review finding C15-1. Device memory is marked at boot and the mark is
/// inherited. Only frames and smaller pieces of device memory are made
/// from it: any other object there would be the kernel keeping its own
/// state in a device's registers. A device frame is mapped for data and
/// for a device, and is never sealed or run.
#[test]
fn device_memory_becomes_frames_and_nothing_else() {
    const DEV_FRAME: u16 = 7;
    const DEV_CHILD: u16 = 8;
    let mut s = S::boot_with_device(20, 16).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    let dev = S::device_untyped_slot();
    s.check().unwrap();
    assert!(s.is_device(obj_of(&s, dev)));
    assert!(!s.is_device(obj_of(&s, u)));
    ok(s.retype(u, Kind::AddressSpace, 0, &[root(SPACE)]));
    ok(s.retype(u, Kind::PageTable, 0, &[root(TABLES[0])]));
    ok(s.map_table(root(TABLES[0]), root(SPACE)));
    ok(s.make_dma_domain(u, S::iommu_control_slot(), root(DEVICE)));
    ok(s.retype(u, Kind::PageTable, 0, &[root(11)]));
    ok(s.map_table(root(11), root(DEVICE)));
    ok(s.bind_grant(S::exec_grant_slot(), root(SPACE), root(GRANT)));

    let before = s.clone();
    for kind in [
        Kind::CNode,
        Kind::Endpoint,
        Kind::Notification,
        Kind::AddressSpace,
        Kind::PageTable,
        Kind::ExecGrant,
        Kind::IommuControl,
        Kind::DmaDomain,
    ] {
        assert_eq!(
            s.retype(dev, kind, 0, &[root(DEV_FRAME)]),
            Err(Error::WrongKind),
            "{kind:?}"
        );
    }
    assert_eq!(
        s.make_dma_domain(dev, S::iommu_control_slot(), root(DEV_FRAME)),
        Err(Error::WrongKind)
    );
    assert!(s == before);

    // Frames straight from it, and no smaller piece of device memory:
    // that piece would need a header, and a header there would be a
    // write to the device (design review D-1).
    ok(s.retype(dev, Kind::Frame, 0, &[root(DEV_FRAME)]));
    assert_eq!(
        s.retype(dev, Kind::Untyped, 13, &[root(DEV_CHILD)]),
        Err(Error::WrongKind)
    );
    ok(s.retype(dev, Kind::Frame, 0, &[root(9)]));
    for slot in [DEV_FRAME, 9] {
        assert!(s.is_device(obj_of(&s, root(slot))), "slot {slot}");
    }
    // Device frames have no headers: sixteen pages of device memory
    // are sixteen frames, to the last unit.
    {
        let mut full = s.clone();
        for slot in [DEV_CHILD, 10] {
            ok(full.retype(dev, Kind::Frame, 0, &[root(slot)]));
        }
        ok(full.retype(dev, Kind::Frame, 14, &[root(FRAME)]));
        ok(full.retype(dev, Kind::Frame, 15, &[root(OTHER_SPACE)]));
        full.check().unwrap();
        // (Memory is looked at before the slot, which is taken.)
        assert_eq!(
            full.retype(dev, Kind::Frame, 0, &[root(FRAME)]),
            Err(Error::NoMemory)
        );
    }
    // Ordinary memory stays ordinary.
    ok(s.retype(u, Kind::Frame, 0, &[root(FRAME)]));
    assert!(!s.is_device(obj_of(&s, root(FRAME))));
    s.check().unwrap();

    // The driver maps its registers, read and write. No device reaches
    // them, to read or to write: that is one device behind another's
    // driver. Ordinary memory a device does reach.
    ok(s.map(root(DEV_FRAME), root(SPACE), Access::Write, None));
    ok(s.store(root(DEV_FRAME)));
    // Its registers are mapped uncached, by the kernel's choice and not
    // the caller's (review finding C30-3).
    assert!(s.mapping(root(DEV_FRAME)).unwrap().unwrap().uncached);
    for access in [Access::Read, Access::Write] {
        let before = s.clone();
        assert_eq!(
            s.map(root(9), root(DEVICE), access, None),
            Err(Error::WrongKind),
            "{access:?}"
        );
        assert!(s == before);
    }
    ok(s.map(root(FRAME), root(DEVICE), Access::Write, None));
    assert!(!s.mapping(root(FRAME)).unwrap().unwrap().uncached);
    ok(s.unmap(root(FRAME)));
    ok(s.unmap(root(DEV_FRAME)));
    s.check().unwrap();
    // Never sealed, so never endorsed; and not run through a bound
    // grant either, which an unsealed frame of ordinary memory can be.
    let before = s.clone();
    assert_eq!(s.seal(root(DEV_FRAME)), Err(Error::WrongKind));
    assert_eq!(
        s.endorse(root(DEV_FRAME), S::exec_grant_slot(), root(10)),
        Err(Error::NotSealed)
    );
    assert_eq!(
        s.map(
            root(DEV_FRAME),
            root(SPACE),
            Access::Exec,
            Some(root(GRANT))
        ),
        Err(Error::WrongKind)
    );
    assert!(s == before);
    ok(s.map(root(FRAME), root(SPACE), Access::Exec, Some(root(GRANT))));

    // Taking the device back takes everything made from it.
    assert_eq!(s.revoke(dev, BIG), Ok(Progress::Done));
    for slot in [DEV_FRAME, DEV_CHILD, 9] {
        assert_eq!(s.cap(root(slot)), Ok(None));
    }
    s.check().unwrap();
}

/// Tables at every level (review finding C38-2): a table goes into any
/// table of the space but one at the last level; an address is the
/// table its entry falls in, however deep; and a mapping there is live
/// only while every table above it, up to the space, is still where it
/// was. The table two below the top is not taken for a top table.
#[test]
fn tables_go_four_levels_down_and_a_mapping_needs_every_level_above() {
    let mut s = world();
    let u = S::BOOT_UNTYPED_SLOT;
    let top = obj_of(&s, root(TABLES[0]));
    let other_top = obj_of(&s, root(TABLES[1]));
    ok(s.retype(
        u,
        Kind::PageTable,
        0,
        &[root(7), root(8), root(9), root(10)],
    ));
    let [t2, t3, t4, spare] = [7, 8, 9, 10].map(|i| obj_of(&s, root(i)));
    ok(s.copy(root(FRAME), root(11), Rights::READ.union(Rights::WRITE)));

    // Not under a table of another space, nor under what is no table.
    assert_eq!(
        s.map_table_under(root(7), root(SPACE), other_top),
        Err(Error::NotConfigured)
    );
    assert_eq!(
        s.map_table_under(root(7), root(SPACE), obj_of(&s, root(FRAME))),
        Err(Error::NotConfigured)
    );
    // Nor under a table that is installed nowhere.
    assert_eq!(
        s.map_table_under(root(7), root(SPACE), t3),
        Err(Error::NotConfigured)
    );
    ok(s.map_table_under(root(7), root(SPACE), top));
    ok(s.map_table_under(root(8), root(SPACE), t2));
    ok(s.map_table_under(root(9), root(SPACE), t3));
    s.check().unwrap();
    assert_eq!(s.table_parent(t4), Some(t3));
    assert_eq!(s.table_parent(t3), Some(t2));
    assert_eq!(s.table_parent(t2), Some(top));
    // The fourth level is the last.
    assert_eq!(
        s.map_table_under(root(10), root(SPACE), t4),
        Err(Error::BadArgument)
    );
    // Each table is in one place, and the walk belongs to one space.
    assert_eq!(
        s.map_table_under(root(9), root(SPACE), t2),
        Err(Error::AlreadyMapped)
    );
    assert_eq!(
        s.map_at(root(11), root(OTHER_SPACE), Some(t4), Access::Write, None),
        Err(Error::NotConfigured)
    );
    // The address at the bottom.
    ok(s.map_at(root(11), root(SPACE), Some(t4), Access::Write, None));
    ok(s.store(root(11)));
    assert_eq!(s.table_entries(t4), Some(1));
    s.check().unwrap();
    // A table that holds tables comes out of nowhere.
    for holder in [TABLES[0], 7, 8] {
        assert_eq!(s.unmap_table(root(holder)), Err(Error::NotEmpty));
    }

    // Take any level above away, by its last capability: the mapping
    // leads nowhere, and nothing goes in below the cut.
    for cut in [TABLES[0], 7, 8] {
        let mut x = s.clone();
        ok(x.delete(root(cut), BIG).map(|_| ()));
        x.check().unwrap();
        assert_eq!(x.store(root(11)), Err(Error::NotMapped), "cut {cut}");
        assert_eq!(
            x.map_table_under(root(10), root(SPACE), t3),
            Err(Error::NotConfigured),
            "cut {cut}"
        );
        // (The spare table's slot is the only free one left.)
        ok(x.delete(root(10), BIG).map(|_| ()));
        ok(x.copy(root(FRAME), root(10), Rights::READ));
        assert_eq!(
            x.map_at(root(10), root(SPACE), Some(t4), Access::Read, None),
            Err(Error::NotConfigured),
            "cut {cut}"
        );
        // The bottom table still holds its entry and is emptied by the
        // capability the mapping was made through, then taken out and
        // used again.
        assert_eq!(x.table_entries(t4), Some(1));
        ok(x.unmap(root(11)));
        assert_eq!(x.table_entries(t4), Some(0));
        if cut == 8 {
            // Its record leads to a table that is gone: it is nowhere.
            assert_eq!(x.unmap_table(root(9)), Err(Error::NotMapped));
        } else {
            ok(x.unmap_table(root(9)));
        }
        ok(x.map_lower_table(root(9), root(OTHER_SPACE)));
        ok(x.map_at(root(11), root(OTHER_SPACE), Some(t4), Access::Write, None));
        ok(x.store(root(11)));
        x.check().unwrap();
    }
    let _ = spare;
}

/// The page of trap stubs of an address space (kernel spec §5.2): named
/// by a mapping, registered once and for good, by the owner of the
/// space, and only a sealed frame of one page that the named capability
/// maps executable there.
#[test]
fn a_trap_page_is_registered_once_by_the_owner_and_is_a_sealed_mapped_page() {
    let mut s = world();
    let u = S::BOOT_UNTYPED_SLOT;
    let (space, frame) = (root(SPACE), root(FRAME));
    let read_write = Rights::READ.union(Rights::WRITE);
    let trap = |s: &S, space: SlotRef| s.obj_view(obj_of(s, space)).unwrap().trap;
    // Generated code: mapped executable, never sealed.
    ok(s.bind_grant(root(GRANT), space, root(7)));
    ok(s.retype(u, Kind::Frame, 0, &[root(8)]));
    ok(s.map(root(8), space, Access::Exec, Some(root(7))));
    assert_eq!(
        s.set_trap_page(space, root(8), false),
        Err(Error::NotSealed)
    );
    // Sealed, and mapped nowhere, readable, or executable elsewhere.
    ok(s.seal(frame));
    ok(s.endorse(frame, root(GRANT), root(9)));
    assert_eq!(s.set_trap_page(space, frame, false), Err(Error::NotMapped));
    ok(s.map(frame, space, Access::Read, None));
    assert_eq!(s.set_trap_page(space, frame, false), Err(Error::NotMapped));
    ok(s.unmap(frame));
    ok(s.map(frame, root(OTHER_SPACE), Access::Exec, Some(root(9))));
    assert_eq!(s.set_trap_page(space, frame, false), Err(Error::NotMapped));
    ok(s.unmap(frame));
    ok(s.map(frame, space, Access::Exec, Some(root(9))));
    // Another capability to the same frame maps nothing.
    ok(s.copy(frame, root(10), Rights::READ));
    assert_eq!(
        s.set_trap_page(space, root(10), false),
        Err(Error::NotMapped)
    );
    ok(s.delete(root(10), BIG).map(|_| ()));
    // Kinds.
    for (a, b) in [(frame, frame), (space, space), (root(DEVICE), frame)] {
        assert_eq!(s.set_trap_page(a, b, false), Err(Error::WrongKind));
    }
    // The owner of the space, who can read the frame: each right alone
    // is not enough.
    ok(s.copy(space, root(10), read_write));
    assert_eq!(
        s.set_trap_page(root(10), frame, false),
        Err(Error::NoRights)
    );
    ok(s.delete(root(10), BIG).map(|_| ()));
    ok(s.copy_owner(space, root(10), Rights::READ.union(Rights::REVOKE)));
    assert_eq!(
        s.set_trap_page(root(10), frame, false),
        Err(Error::NoRights)
    );
    ok(s.delete(root(10), BIG).map(|_| ()));
    // Nor is a capability to the frame that cannot read it.
    ok(s.copy(frame, root(10), Rights::WRITE));
    assert_eq!(
        s.set_trap_page(space, root(10), false),
        Err(Error::NoRights)
    );
    ok(s.delete(root(10), BIG).map(|_| ()));
    assert_eq!(trap(&s, space), None);
    s.check().unwrap();
    // Registered, with dispatch; and then never again, whatever is named.
    let stubs = (
        obj_of(&s, frame),
        s.obj_view(obj_of(&s, frame)).unwrap().born,
    );
    ok(s.set_trap_page(space, frame, true));
    assert_eq!(trap(&s, space), Some((stubs.0, stubs.1, true)));
    assert_eq!(trap(&s, root(OTHER_SPACE)), None);
    for dispatch in [false, true] {
        assert_eq!(
            s.set_trap_page(space, frame, dispatch),
            Err(Error::AlreadyBound)
        );
    }
    s.check().unwrap();
    // It outlives its mapping and its frame, and goes with the address
    // space object: one made from the same memory has none.
    ok(s.unmap(frame));
    ok(s.delete(root(9), BIG).map(|_| ()));
    ok(s.delete(frame, BIG).map(|_| ()));
    assert_eq!(trap(&s, space), Some((stubs.0, stubs.1, true)));
    s.check().unwrap();
    let old = obj_of(&s, space);
    ok(s.delete(root(7), BIG).map(|_| ()));
    ok(s.delete(root(8), BIG).map(|_| ()));
    ok(s.delete(space, BIG).map(|_| ()));
    assert_eq!(s.obj_view(old).unwrap().trap, None);
    ok(s.retype(u, Kind::AddressSpace, 0, &[space]));
    assert_eq!(trap(&s, space), None);
    s.check().unwrap();
}

/// A frame of more than one page is no trap page.
#[test]
fn a_trap_page_is_one_page() {
    let mut s = world();
    let (space, large) = (root(SPACE), root(8));
    ok(s.retype(S::BOOT_UNTYPED_SLOT, Kind::Frame, 13, &[large]));
    ok(s.seal(large));
    ok(s.endorse(large, root(GRANT), root(9)));
    ok(s.map(large, space, Access::Exec, Some(root(9))));
    assert_eq!(
        s.set_trap_page(space, large, false),
        Err(Error::BadArgument)
    );
    assert_eq!(s.obj_view(obj_of(&s, space)).unwrap().trap, None);
}

/// The memory a system is made from, in several ranges as a machine
/// has it: each further range is an untyped object like the first,
/// apart from everything else, that hands out its own memory and is
/// taken back by itself.
#[test]
fn memory_in_several_ranges_is_one_untyped_object_for_each() {
    let s = S::boot_with_device(16, 14).unwrap();
    let mut s = s.with_memory(&[14, 13]).unwrap();
    s.check().unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    let (m0, m1) = (S::memory_untyped_slot_of(0), S::memory_untyped_slot_of(1));
    assert_eq!((m0, m1), (root(2), root(3)));
    let view = |s: &S, at: SlotRef| s.obj_view(obj_of(s, at)).unwrap();
    for at in [m0, m1] {
        let o = view(&s, at);
        assert_eq!(o.kind, Some(Kind::Untyped));
        assert!(!o.device && o.parent.is_none() && o.caps == 1);
        assert_eq!(s.cap(at).unwrap().unwrap().rights, Rights::ALL);
    }
    assert_eq!((view(&s, m0).bits, view(&s, m1).bits), (14, 13));
    // What is made from a range lies in that range.
    ok(s.retype(m0, Kind::Untyped, 12, &[root(5)]));
    ok(s.retype(m1, Kind::Untyped, 12, &[root(6)]));
    ok(s.retype(u, Kind::Untyped, 12, &[root(7)]));
    s.check().unwrap();
    for (child, range) in [(5, m0), (6, m1), (7, u)] {
        let (c, r) = (view(&s, root(child)), view(&s, range));
        assert_eq!(c.parent, Some(obj_of(&s, range)));
        assert!(c.base >= r.base && c.base + (1 << c.bits) <= r.base + (1 << r.bits));
    }
    // One range is taken back; the others keep what they made.
    assert_eq!(s.revoke(m0, BIG), Ok(Progress::Done));
    s.check().unwrap();
    assert!(s.cap(root(5)).unwrap().is_none());
    assert!(s.cap(root(6)).unwrap().is_some() && s.cap(root(7)).unwrap().is_some());
    assert_eq!(view(&s, m0).watermark, 0);
    // A size out of range, more ranges than the root CNode has slots
    // for before those given out from its end, and a slot that is
    // taken are refused.
    let fresh = || S::boot_with_device(16, 14).unwrap();
    assert_eq!(fresh().with_memory(&[3]).err(), Some(Error::BadArgument));
    assert_eq!(fresh().with_memory(&[41]).err(), Some(Error::BadArgument));
    assert!(fresh().with_memory(&[12; 10]).is_ok());
    assert_eq!(
        fresh().with_memory(&[12; 11]).err(),
        Some(Error::BadArgument)
    );
    // The slots at the end are kept for what they are for, in a
    // system without a SchedControl too.
    let bare = || S::boot_full(16).unwrap();
    assert!(bare().with_memory(&[12; 10]).is_ok());
    assert_eq!(
        bare().with_memory(&[12; 11]).err(),
        Some(Error::BadArgument)
    );
    let two = S::boot_full(16).unwrap().with_devices(&[14, 14]).unwrap();
    assert!(two.clone().with_memory(&[12; 9]).is_ok());
    assert_eq!(two.with_memory(&[12; 10]).err(), Some(Error::BadArgument));
    let mut used = fresh();
    ok(used.retype(u, Kind::Untyped, 12, &[root(2)]));
    assert_eq!(used.with_memory(&[12]).err(), Some(Error::BadArgument));
    fresh().with_memory(&[12; 10]).unwrap().check().unwrap();
}

/// The page the kernel publishes (review finding C-T-10): read by
/// whoever holds a capability to it, and written, run, sealed or
/// reached by a device by nobody, whatever rights a capability has.
#[test]
fn a_published_page_is_read_and_nothing_else() {
    let mut s = world().with_published().unwrap();
    s.check().unwrap();
    let page = s.published().unwrap();
    let at = (0..16u16)
        .map(root)
        .find(|r| s.cap(*r).unwrap().is_some_and(|c| c.obj == page))
        .unwrap();
    let cap = s.cap(at).unwrap().unwrap();
    assert_eq!(cap.kind, Kind::Frame);
    assert_eq!(cap.rights, Rights::READ.union(Rights::REVOKE));
    // Not written, not run, not a device's, not sealed, no trap page.
    assert_eq!(
        s.map(at, root(SPACE), Access::Write, None),
        Err(Error::WrongKind)
    );
    assert_eq!(
        s.map(at, root(SPACE), Access::Exec, Some(root(GRANT))),
        Err(Error::WrongKind)
    );
    assert_eq!(
        s.map(at, root(DEVICE), Access::Read, None),
        Err(Error::WrongKind)
    );
    assert_eq!(s.seal(at), Err(Error::WrongKind));
    assert_eq!(
        s.set_trap_page(root(SPACE), at, false),
        Err(Error::WrongKind)
    );
    assert_eq!(s.endorse(at, root(GRANT), root(8)), Err(Error::WrongKind));
    // Read, in two spaces through two capabilities.
    ok(s.map(at, root(SPACE), Access::Read, None));
    ok(s.copy(at, root(7), Rights::READ));
    ok(s.map(root(7), root(OTHER_SPACE), Access::Read, None));
    assert_eq!(s.store(at), Err(Error::NoRights));
    assert_eq!(s.store(root(7)), Err(Error::NoRights));
    s.check().unwrap();
    // The kernel writes it, mapped or not: that is no program's store.
    assert_eq!(s.frame_version(page), Some(0));
    ok(s.publish());
    assert_eq!(s.frame_version(page), Some(1));
    s.check().unwrap();
    // It is of no untyped object, and nothing is made of it.
    assert_eq!(
        s.retype(at, Kind::Frame, 0, &[root(8)]),
        Err(Error::WrongKind)
    );
    // Revoked, the copies and their mappings go and the page stays.
    assert_eq!(s.revoke(at, BIG), Ok(Progress::Done));
    assert_eq!(s.cap(root(7)), Ok(None));
    assert_eq!(s.published(), Some(page));
    assert!(s.mapping(at).unwrap().is_some());
    // With the last capability the mapping goes and the page with
    // it; no untyped object gains its memory, and none is published
    // after that.
    let before = s.clone();
    assert_eq!(s.delete(at, BIG), Ok(Progress::Done));
    assert_eq!(s.published(), None);
    assert_eq!(s.publish(), Err(Error::NotConfigured));
    assert_eq!(
        s.cap(S::BOOT_UNTYPED_SLOT).unwrap(),
        before.cap(S::BOOT_UNTYPED_SLOT).unwrap()
    );
    s.check().unwrap();
}
