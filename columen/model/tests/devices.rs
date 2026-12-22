//! Devices and the DMA domains they are attached to, case by case
//! (hardware layer design §5e, H5-7).
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use columen_model::{Error, Kind, ObjId, Progress, Rights, SlotRef, State};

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

const DOMAIN: u16 = 2;
const OTHER: u16 = 3;

/// Two DMA domains and three devices, as the kernel hands them over.
fn world() -> (S, [SlotRef; 3]) {
    let mut s = S::boot_full(20).unwrap().with_groups(3).unwrap();
    let u = S::BOOT_UNTYPED_SLOT;
    ok(s.make_dma_domain(u, S::iommu_control_slot(), root(DOMAIN)));
    ok(s.make_dma_domain(u, S::iommu_control_slot(), root(OTHER)));
    let devices = [0, 1, 2].map(|n| s.group_slot(n).unwrap());
    s.check().unwrap();
    (s, devices)
}

/// The kernel makes devices at boot and nobody else does: not from
/// memory, and not from device memory.
#[test]
fn a_device_is_made_at_boot_and_never_from_memory() {
    let (mut s, devices) = world();
    for slot in devices {
        let cap = s.cap(slot).unwrap().unwrap();
        assert_eq!((cap.kind, cap.rights), (Kind::Device, Rights::ALL));
        assert_eq!(s.attached_to(cap.obj), None);
    }
    let ids: Vec<ObjId> = devices.iter().map(|d| obj_of(&s, *d)).collect();
    assert!(ids[0] != ids[1] && ids[1] != ids[2] && ids[0] != ids[2]);
    assert_eq!(
        s.retype(S::BOOT_UNTYPED_SLOT, Kind::Device, 0, &[root(5)]),
        Err(Error::WrongKind)
    );
    let mut d = S::boot_with_device(20, 16).unwrap();
    assert_eq!(
        d.retype(S::device_untyped_slot(), Kind::Device, 0, &[root(5)]),
        Err(Error::WrongKind)
    );
    // A state booted without any has none.
    assert_eq!(S::boot_full(20).unwrap().group_slot(0), None);
    // No room, no devices.
    assert_eq!(
        State::<6, 6>::boot_full(20).unwrap().with_groups(8).err(),
        Some(Error::BadArgument)
    );
}

/// Attaching needs the write right on the domain and on the device,
/// and capabilities of those two kinds.
#[test]
fn attaching_needs_both_capabilities_with_the_write_right() {
    let (mut s, [a, _, _]) = world();
    ok(s.copy(root(DOMAIN), root(5), Rights::READ));
    ok(s.copy(a, root(6), Rights::READ));
    assert_eq!(s.attach(root(5), a), Err(Error::NoRights));
    assert_eq!(s.attach(root(DOMAIN), root(6)), Err(Error::NoRights));
    assert_eq!(s.attach(a, a), Err(Error::WrongKind));
    assert_eq!(s.attach(root(DOMAIN), root(DOMAIN)), Err(Error::WrongKind));
    assert_eq!(
        s.attach(root(DOMAIN), S::iommu_control_slot()),
        Err(Error::WrongKind)
    );
    assert_eq!(s.attach(root(DOMAIN), root(7)), Err(Error::EmptySlot));
    assert_eq!(s.attach(root(7), a), Err(Error::EmptySlot));
    assert_eq!(s.attached_to(obj_of(&s, a)), None);
    assert_eq!(s.devices_of(obj_of(&s, root(DOMAIN))), Some(0));
    // A copy with the write right is as good as the first.
    ok(s.copy(a, root(7), Rights::WRITE));
    ok(s.copy(root(DOMAIN), root(8), Rights::WRITE));
    ok(s.attach(root(8), root(7)));
    assert_eq!(s.attached_to(obj_of(&s, a)), Some(obj_of(&s, root(DOMAIN))));
    // The same refusals for letting go.
    assert_eq!(s.detach_from(root(5), a), Err(Error::NoRights));
    assert_eq!(s.detach_from(root(DOMAIN), root(6)), Err(Error::NoRights));
    assert_eq!(s.detach_from(a, a), Err(Error::WrongKind));
    assert_eq!(s.attached_to(obj_of(&s, a)), Some(obj_of(&s, root(DOMAIN))));
    s.check().unwrap();
}

/// A device is attached to one domain at most; a domain may have
/// several. Detaching names the domain the device is attached to.
#[test]
fn a_device_is_attached_to_one_domain_at_most() {
    let (mut s, [a, b, c]) = world();
    let (domain, other) = (obj_of(&s, root(DOMAIN)), obj_of(&s, root(OTHER)));
    ok(s.attach(root(DOMAIN), a));
    assert_eq!(s.attach(root(DOMAIN), a), Err(Error::AlreadyMapped));
    assert_eq!(s.attach(root(OTHER), a), Err(Error::AlreadyMapped));
    ok(s.attach(root(DOMAIN), b));
    ok(s.attach(root(OTHER), c));
    assert_eq!(
        (s.devices_of(domain), s.devices_of(other)),
        (Some(2), Some(1))
    );
    s.check().unwrap();
    // Not from a domain it is not attached to, and not twice.
    assert_eq!(s.detach_from(root(OTHER), a), Err(Error::NotMapped));
    ok(s.detach_from(root(DOMAIN), a));
    assert_eq!(s.detach_from(root(DOMAIN), a), Err(Error::NotMapped));
    assert_eq!(s.attached_to(obj_of(&s, a)), None);
    assert_eq!(s.attached_to(obj_of(&s, b)), Some(domain));
    assert_eq!(
        (s.devices_of(domain), s.devices_of(other)),
        (Some(1), Some(1))
    );
    // And then to another.
    ok(s.attach(root(OTHER), a));
    assert_eq!(s.attached_to(obj_of(&s, a)), Some(other));
    s.check().unwrap();
}

/// The last capability to a domain goes: every device attached to it
/// is blocked again, in that step, and can be attached elsewhere. A
/// copy that goes changes nothing.
#[test]
fn a_domain_that_goes_lets_go_of_its_devices() {
    let (mut s, [a, b, c]) = world();
    let (va, vb, vc) = (obj_of(&s, a), obj_of(&s, b), obj_of(&s, c));
    let other = obj_of(&s, root(OTHER));
    ok(s.attach(root(DOMAIN), a));
    ok(s.attach(root(DOMAIN), b));
    ok(s.attach(root(OTHER), c));
    ok(s.copy(root(DOMAIN), root(5), Rights::ALL));
    assert_eq!(s.delete(root(5), BIG), Ok(Progress::Done));
    assert!(s.attached_to(va).is_some() && s.attached_to(vb).is_some());
    s.check().unwrap();
    assert_eq!(s.delete(root(DOMAIN), BIG), Ok(Progress::Done));
    assert_eq!((s.attached_to(va), s.attached_to(vb)), (None, None));
    assert_eq!(s.attached_to(vc), Some(other));
    s.check().unwrap();
    ok(s.attach(root(OTHER), a));
    // A revoke of the memory the domains were made from takes them
    // all, and their devices are blocked.
    assert_eq!(s.revoke(S::BOOT_UNTYPED_SLOT, BIG), Ok(Progress::Done));
    assert_eq!(
        (s.attached_to(va), s.attached_to(vb), s.attached_to(vc)),
        (None, None, None)
    );
    s.check().unwrap();
}

/// The last capability to a device goes: its domain no longer counts
/// it. A copy that goes changes nothing, and a revoke of the first
/// capability takes the copies and leaves the device attached.
#[test]
fn a_device_that_goes_lets_go_of_its_domain() {
    let (mut s, [a, b, _]) = world();
    let domain = obj_of(&s, root(DOMAIN));
    let va = obj_of(&s, a);
    ok(s.attach(root(DOMAIN), a));
    ok(s.attach(root(DOMAIN), b));
    ok(s.copy(a, root(5), Rights::ALL));
    assert_eq!(s.delete(root(5), BIG), Ok(Progress::Done));
    assert_eq!(s.devices_of(domain), Some(2));
    ok(s.copy(a, root(5), Rights::ALL));
    assert_eq!(s.revoke(a, BIG), Ok(Progress::Done));
    assert!(!s.holds(root(5)));
    assert_eq!(s.attached_to(va), Some(domain));
    s.check().unwrap();
    assert_eq!(s.delete(a, BIG), Ok(Progress::Done));
    assert_eq!(s.devices_of(domain), Some(1));
    assert_eq!(s.object_kind(va), None);
    s.check().unwrap();
    // The device is gone for good: nothing makes another.
    assert_eq!(
        s.retype(S::BOOT_UNTYPED_SLOT, Kind::Device, 0, &[a]),
        Err(Error::WrongKind)
    );
}
