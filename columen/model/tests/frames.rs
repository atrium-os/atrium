//! Frames, mappings and sealing, case by case (review findings H1 and H2).
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use columen_model::{Access, Error, Kind, ObjId, Progress, Rights, SlotRef, State};

type S = State<16, 12>;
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

/// A frame, two address spaces, a DMA domain and an unbound exec grant.
fn world() -> S {
    let mut s = S::boot(20).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    ok(s.retype(u, Kind::Frame, 0, &[root(FRAME)]));
    ok(s.retype(u, Kind::AddressSpace, 0, &[root(SPACE), root(OTHER_SPACE)]));
    ok(s.retype(u, Kind::DmaDomain, 0, &[root(DEVICE)]));
    ok(s.retype(u, Kind::ExecGrant, 0, &[root(GRANT)]));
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
        s.map(root(FRAME), root(10), Access::Read, None),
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
    ok(s.bind_grant(root(GRANT), root(SPACE)));
    ok(s.copy(root(FRAME), root(7), Rights::ALL));
    ok(s.copy(root(FRAME), root(8), Rights::ALL));

    // Writable first: no executable mapping anywhere, not even elsewhere.
    ok(s.map(root(7), root(OTHER_SPACE), Access::Write, None));
    assert_eq!(
        s.map(root(FRAME), root(SPACE), Access::Exec, Some(root(GRANT))),
        Err(Error::MappingConflict)
    );
    ok(s.unmap(root(7)));
    ok(s.map(root(7), root(DEVICE), Access::Write, None));
    assert_eq!(
        s.map(root(FRAME), root(SPACE), Access::Exec, Some(root(GRANT))),
        Err(Error::MappingConflict),
        "a device could rewrite the code"
    );
    ok(s.unmap(root(7)));

    // Executable first: no writable mapping anywhere.
    ok(s.map(root(FRAME), root(SPACE), Access::Exec, Some(root(GRANT))));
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
        s.map(root(FRAME), root(DEVICE), Access::Exec, Some(root(GRANT))),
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
    // An unbound grant (the verifier's) is for sealed code only.
    assert_eq!(
        s.map(root(FRAME), root(SPACE), Access::Exec, Some(root(GRANT))),
        Err(Error::NoRights),
        "not sealed, so nobody could have checked it"
    );
    ok(s.retype(u, Kind::Frame, 0, &[root(7)]));
    ok(s.seal(root(7)));
    ok(s.map(root(7), root(SPACE), Access::Exec, Some(root(GRANT))));
    ok(s.unmap(root(7)));
    ok(s.map(root(7), root(OTHER_SPACE), Access::Exec, Some(root(GRANT))));
    ok(s.unmap(root(7)));

    // A bound grant (a JIT's) works in its own address space only, there
    // also for frames that are not sealed.
    ok(s.retype(u, Kind::ExecGrant, 0, &[root(8)]));
    ok(s.copy(root(8), root(9), Rights::READ));
    assert_eq!(
        s.bind_grant(root(9), root(SPACE)),
        Err(Error::NoRights),
        "a read-only copy cannot bind it"
    );
    ok(s.bind_grant(root(8), root(SPACE)));
    assert_eq!(
        s.bind_grant(root(8), root(OTHER_SPACE)),
        Err(Error::BadArgument),
        "bound once"
    );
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
    ok(s.bind_grant(root(GRANT), root(SPACE)));
    assert_eq!(s.delete(root(SPACE), BIG), Ok(Progress::Done));
    ok(s.retype(S::BOOT_UNTYPED_SLOT, Kind::AddressSpace, 0, &[root(SPACE)]));
    assert_eq!(
        s.map(root(FRAME), root(SPACE), Access::Exec, Some(root(GRANT))),
        Err(Error::NoRights)
    );
    s.check().unwrap();
}
