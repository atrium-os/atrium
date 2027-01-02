//! Interrupts for drivers, case by case (hardware layer design §5e,
//! H5-16).
#![allow(
    // The model's states are large and these tests hold several by
    // value; the gate gives test threads the stack for it.
    clippy::large_unopt_stack_frames,
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use columen_model::{
    Error, Fired, Irq, Kind, ObjId, Progress, Rights, Signalled, SlotRef, State, ENTRIES,
    FIRST_LINE, MOST_LINES, MOST_UNANSWERED,
};

type S = State<24, 16>;
const BIG: u32 = 1_000_000;
const U: SlotRef = S::BOOT_UNTYPED_SLOT;

fn slot(cnode: ObjId, index: u16) -> SlotRef {
    SlotRef { cnode, index }
}
fn root(index: u16) -> SlotRef {
    slot(S::ROOT_CNODE, index)
}
#[track_caller]
fn ok(r: Result<(), Error>) {
    assert_eq!(r, Ok(()));
}
fn obj_of(s: &S, r: SlotRef) -> ObjId {
    s.cap(r).unwrap().unwrap().obj
}

// In the root: the driver's CNode, a notification, memory for the
// driver.
const BOX: u16 = 2;
const NTFN: u16 = 3;
const MEMORY: u16 = 4;
const SPARE: u16 = 5;
// In the driver's CNode: its copy of the device's capability, its
// handlers, its capabilities to the notification.
const DEVICE: u16 = 1;
const HANDLER: u16 = 2;
const SECOND: u16 = 3;
const BADGED: u16 = 4;
const THIRD: u16 = 5;

struct W {
    s: S,
    control: SlotRef,
    /// The capabilities of groups 0 and 1, where the kernel put them.
    groups: [SlotRef; 2],
    bx: ObjId,
    n: ObjId,
}

impl W {
    fn at(&self, index: u16) -> SlotRef {
        slot(self.bx, index)
    }
    /// A handler for one entry of group 0, through the driver's copy.
    fn issue(&mut self, index: u8, core: u8, dst: u16) -> Result<(), Error> {
        let (control, memory, device, dst) =
            (self.control, root(MEMORY), self.at(DEVICE), self.at(dst));
        self.s
            .issue_handler(control, memory, device, (index, 1), core, dst)
    }
    fn handler(&self, index: u16) -> ObjId {
        obj_of(&self.s, self.at(index))
    }
}

/// A driver with a copy of group 0's capability, a notification with
/// a capability that signals bit 4, and memory to make handlers from.
fn world() -> W {
    let mut s = S::boot_full(20)
        .unwrap()
        .with_groups(2)
        .unwrap()
        .with_irq_control()
        .unwrap();
    let control = s.irq_control_slot().unwrap();
    let groups = [0, 1].map(|n| s.group_slot(n).unwrap());
    ok(s.retype(U, Kind::CNode, 0, &[root(BOX)]));
    ok(s.retype(U, Kind::Untyped, 12, &[root(MEMORY)]));
    ok(s.retype(root(MEMORY), Kind::Notification, 0, &[root(NTFN)]));
    let bx = obj_of(&s, root(BOX));
    let n = obj_of(&s, root(NTFN));
    ok(s.copy(groups[0], slot(bx, DEVICE), Rights::ALL));
    ok(s.mint(root(NTFN), slot(bx, BADGED), Rights::ALL, 1 << 4));
    s.check().unwrap();
    W {
        s,
        control,
        groups,
        bx,
        n,
    }
}

/// The same with a handler for entry 3 on core 1, bound to the
/// notification with the badged capability.
fn bound() -> W {
    let mut w = world();
    ok(w.issue(3, 1, HANDLER));
    let (h, n) = (w.at(HANDLER), w.at(BADGED));
    ok(w.s.set_notification(h, n));
    w.s.check().unwrap();
    w
}

#[test]
fn a_handler_is_made_only_through_the_control_and_a_devices_capability() {
    let mut w = world();
    assert_eq!(
        w.s.retype(root(MEMORY), Kind::IrqHandler, 0, &[root(SPARE)]),
        Err(Error::WrongKind)
    );
    assert_eq!(
        w.s.retype(U, Kind::IrqControl, 0, &[root(SPARE)]),
        Err(Error::WrongKind)
    );
    let before = w.s.clone();
    let (control, device, dst) = (w.control, w.at(DEVICE), w.at(HANDLER));
    // Not with the notification in place of the control or the device.
    assert_eq!(
        w.s.issue_handler(root(NTFN), root(MEMORY), device, (0, 1), 0, dst),
        Err(Error::WrongKind)
    );
    assert_eq!(
        w.s.issue_handler(control, root(MEMORY), root(NTFN), (0, 1), 0, dst),
        Err(Error::WrongKind)
    );
    // Not with a capability that may only be read.
    ok(w.s.copy(device, w.at(THIRD), Rights::READ));
    let weak = w.at(THIRD);
    assert_eq!(
        w.s.issue_handler(control, root(MEMORY), weak, (0, 1), 0, dst),
        Err(Error::NoRights)
    );
    ok(w.s.copy(control, w.at(SECOND), Rights::READ));
    let weak_control = w.at(SECOND);
    assert_eq!(
        w.s.issue_handler(weak_control, root(MEMORY), device, (0, 1), 0, dst),
        Err(Error::NoRights)
    );
    // Not into a slot that is taken, and then nothing is made.
    let seen = w.s.clone();
    assert_eq!(
        w.s.issue_handler(control, root(MEMORY), device, (0, 1), 0, device),
        Err(Error::OccupiedSlot)
    );
    assert!(w.s == seen);
    let _ = before;
    ok(w.issue(3, 1, HANDLER));
    w.s.check().unwrap();
    let h = w.handler(HANDLER);
    assert_eq!(
        w.s.irq_of(h),
        Some(Irq {
            group: 0,
            index: 3,
            count: 1,
            core: 1,
            vector: 0
        })
    );
    assert_eq!(w.s.irq_state(h), Some((false, 0, false)));
}

#[test]
fn a_span_is_a_power_of_two_inside_the_table_that_no_other_handler_has() {
    let mut w = world();
    let (control, device) = (w.control, w.at(DEVICE));
    let issue = |w: &mut W, index: u8, count: u8, dst: u16| {
        let dst = w.at(dst);
        w.s.issue_handler(control, root(MEMORY), device, (index, count), 0, dst)
    };
    for (index, count) in [
        (0, 0),
        (0, 3),
        (0, 64),
        (2, 4),
        (ENTRIES, 2),
        (ENTRIES + 1, 1),
        (ENTRIES - 1, 2),
        (48, 32),
    ] {
        let before = w.s.clone();
        assert_eq!(
            issue(&mut w, index, count, HANDLER),
            Err(Error::BadArgument),
            "{index} {count}"
        );
        assert!(w.s == before);
    }
    ok(issue(&mut w, 8, 8, HANDLER));
    for (index, count) in [(8, 1), (15, 1), (0, 16), (12, 4), (0, 32)] {
        assert_eq!(
            issue(&mut w, index, count, SECOND),
            Err(Error::AlreadyBound),
            "{index} {count}"
        );
    }
    ok(issue(&mut w, 16, 1, SECOND));
    w.s.check().unwrap();
    // The other group's table is its own.
    let other = w.groups[1];
    let dst = w.at(THIRD);
    ok(w.s
        .with_vectors(3)
        .issue_handler(control, root(MEMORY), other, (8, 8), 0, dst)
        .and(Ok(())));
}

#[test]
fn a_cores_vectors_go_round_and_run_out() {
    let mut w = world();
    w.s = w.s.clone().with_vectors(2);
    ok(w.issue(0, 1, HANDLER));
    ok(w.issue(1, 1, SECOND));
    let vectors = [HANDLER, SECOND].map(|i| w.s.irq_of(w.handler(i)).unwrap().vector);
    assert_eq!(vectors, [0, 1]);
    let before = w.s.clone();
    assert_eq!(w.issue(2, 1, THIRD), Err(Error::NoVector));
    assert!(w.s == before);
    // Another core has its own.
    ok(w.issue(2, 0, THIRD));
    assert_eq!(w.s.irq_of(w.handler(THIRD)).unwrap().vector, 0);
    // A core this state cannot name.
    let (control, device) = (w.control, w.at(DEVICE));
    assert_eq!(
        w.s.issue_handler(control, root(MEMORY), device, (5, 1), 200, root(SPARE)),
        Err(Error::BadArgument)
    );
    // The vector given back is the last to be given again: the turn
    // stands after it.
    assert_eq!(w.s.delete(w.at(HANDLER), BIG), Ok(Progress::Done));
    w.s.check().unwrap();
    ok(w.issue(0, 1, HANDLER));
    assert_eq!(w.s.irq_of(w.handler(HANDLER)).unwrap().vector, 0);
    assert_eq!(w.s.delete(w.at(SECOND), BIG), Ok(Progress::Done));
    assert_eq!(w.s.delete(w.at(HANDLER), BIG), Ok(Progress::Done));
    ok(w.issue(0, 1, HANDLER));
    assert_eq!(w.s.irq_of(w.handler(HANDLER)).unwrap().vector, 1);
    w.s.check().unwrap();
}

#[test]
fn an_arrival_signals_once_and_the_next_only_after_the_driver_answers() {
    let mut w = bound();
    let h = w.handler(HANDLER);
    // Nothing for another entry or another group.
    assert_eq!(w.s.fire(0, 4), Ok(Fired::Refused));
    assert_eq!(w.s.fire(1, 3), Ok(Fired::Refused));
    assert_eq!(w.s.bits_of(w.n), 0);
    assert_eq!(w.s.fire(0, 3), Ok(Fired::Delivered(h, Signalled::Kept)));
    assert_eq!(w.s.bits_of(w.n), 1 << 4);
    assert_eq!(w.s.irq_state(h), Some((true, 0, false)));
    w.s.check().unwrap();
    assert_eq!(w.s.fire(0, 3), Ok(Fired::Counted(h)));
    assert_eq!(w.s.irq_state(h), Some((true, 1, false)));
    assert_eq!(w.s.ack(w.at(HANDLER)), Ok(false));
    assert_eq!(w.s.irq_state(h), Some((false, 0, false)));
    assert_eq!(w.s.fire(0, 3), Ok(Fired::Delivered(h, Signalled::Kept)));
    w.s.check().unwrap();
}

#[test]
fn a_storm_switches_the_entry_off_until_the_driver_answers() {
    let mut w = bound();
    let h = w.handler(HANDLER);
    assert!(matches!(w.s.fire(0, 3), Ok(Fired::Delivered(..))));
    for n in 1..MOST_UNANSWERED {
        assert_eq!(w.s.fire(0, 3), Ok(Fired::Counted(h)), "{n}");
        w.s.check().unwrap();
    }
    assert_eq!(w.s.fire(0, 3), Ok(Fired::Stormed(h)));
    w.s.check().unwrap();
    assert_eq!(w.s.irq_state(h), Some((true, MOST_UNANSWERED, true)));
    // Off: the machine refuses what the device raises now, and the
    // kernel counts nothing.
    let before = w.s.clone();
    for _ in 0..10 {
        assert_eq!(w.s.fire(0, 3), Ok(Fired::Refused));
    }
    assert!(w.s == before);
    assert_eq!(w.s.handler_for(0, 3), None);
    // The acknowledgement says it had been off, and it is on again.
    assert_eq!(w.s.ack(w.at(HANDLER)), Ok(true));
    assert_eq!(w.s.handler_for(0, 3), Some(h));
    assert!(matches!(w.s.fire(0, 3), Ok(Fired::Delivered(..))));
    w.s.check().unwrap();
}

#[test]
fn a_line_arrives_once_for_each_ack() {
    let mut w = world();
    let line = FIRST_LINE + 1;
    assert_eq!(w.issue(line, 1, HANDLER), Err(Error::BadArgument));
    w.s = w.s.with_lines(0, 2).unwrap();
    assert!(w.s.clone().with_lines(0, MOST_LINES + 1).is_err());
    assert_eq!(w.issue(line + 1, 1, HANDLER), Err(Error::BadArgument));
    ok(w.issue(line, 1, HANDLER));
    let (h, n) = (w.at(HANDLER), w.at(BADGED));
    ok(w.s.set_notification(h, n));
    let handler = w.handler(HANDLER);
    for _ in 0..3 {
        assert!(matches!(w.s.fire(0, line), Ok(Fired::Delivered(..))));
        assert_eq!(w.s.irq_state(handler), Some((true, 0, true)));
        w.s.check().unwrap();
        assert_eq!(w.s.fire(0, line), Ok(Fired::Refused));
        // Off as after every arrival, and so no storm.
        assert_eq!(w.s.ack(h), Ok(false));
        w.s.check().unwrap();
    }
}

#[test]
fn a_handler_without_a_notification_delivers_nothing() {
    let mut w = world();
    ok(w.issue(3, 1, HANDLER));
    assert_eq!(w.s.fire(0, 3), Ok(Fired::Refused));
    let (h, n) = (w.at(HANDLER), w.at(BADGED));
    // The notification's capability must be one that may signal.
    ok(w.s.copy(n, w.at(THIRD), Rights::READ));
    assert_eq!(w.s.set_notification(h, w.at(THIRD)), Err(Error::NoRights));
    assert_eq!(w.s.set_notification(n, n), Err(Error::WrongKind));
    ok(w.s.set_notification(h, n));
    assert!(matches!(w.s.fire(0, 3), Ok(Fired::Delivered(..))));
    // The driver's own capability may go: the handler has its copy.
    assert_eq!(w.s.delete(n, BIG), Ok(Progress::Done));
    assert_eq!(w.s.ack(h), Ok(false));
    assert!(matches!(w.s.fire(0, 3), Ok(Fired::Delivered(..))));
    w.s.check().unwrap();
}

/// A handler takes one notification, once. Whoever revokes it
/// unbinds the handler for good, as whoever revokes the device does.
#[test]
fn a_handler_takes_one_notification_and_is_unbound_when_it_goes() {
    let mut w = bound();
    let (h, n) = (w.at(HANDLER), w.at(BADGED));
    let id = w.handler(HANDLER);
    assert!(matches!(w.s.fire(0, 3), Ok(Fired::Delivered(..))));
    ok(w.s.copy(root(NTFN), w.at(THIRD), Rights::ALL));
    let before = w.s.clone();
    assert_eq!(
        w.s.set_notification(h, w.at(THIRD)),
        Err(Error::AlreadyBound)
    );
    assert!(w.s == before);
    assert_eq!(w.s.revoke(root(NTFN), BIG), Ok(Progress::Done));
    w.s.check().unwrap();
    assert_eq!(w.s.irq_of(id), None);
    assert_eq!(w.s.irq_state(id), Some((false, 0, false)));
    assert_eq!(w.s.fire(0, 3), Ok(Fired::Refused));
    assert_eq!(w.s.ack(h), Err(Error::NotMapped));
    ok(w.s.mint(root(NTFN), n, Rights::ALL, 1 << 7));
    assert_eq!(w.s.set_notification(h, n), Err(Error::NotMapped));
    // The entry is free for a new handler, which takes the new
    // capability.
    ok(w.issue(3, 1, SECOND));
    ok(w.s.set_notification(w.at(SECOND), n));
    assert!(matches!(w.s.fire(0, 3), Ok(Fired::Delivered(..))));
    assert_eq!(w.s.bits_of(w.n) & (1 << 7), 1 << 7);
    // Deleting the unbound handler lets go of the device's copy it
    // still held.
    assert_eq!(w.s.delete(h, BIG), Ok(Progress::Done));
    w.s.check().unwrap();
}

/// Review finding C-H5-32: a driver that loses a device loses its
/// interrupts in that step.
#[test]
fn revoking_the_devices_capability_unbinds_the_handlers_issued_through_it() {
    let mut w = bound();
    let h = w.handler(HANDLER);
    assert!(matches!(w.s.fire(0, 3), Ok(Fired::Delivered(..))));
    assert_eq!(w.s.ack(w.at(HANDLER)), Ok(false));
    let bits = w.s.bits_of(w.n);
    // Whoever issued the device takes it back from the driver.
    assert_eq!(w.s.revoke(w.groups[0], BIG), Ok(Progress::Done));
    w.s.check().unwrap();
    assert_eq!(w.s.cap(w.at(DEVICE)), Ok(None));
    assert_eq!(w.s.irq_of(h), None);
    assert_eq!(w.s.fire(0, 3), Ok(Fired::Refused));
    assert_eq!(w.s.bits_of(w.n), bits);
    // The handler is still an object the driver holds, and is good for
    // nothing: it cannot be bound again.
    assert_eq!(obj_of(&w.s, w.at(HANDLER)), h);
    assert_eq!(w.s.ack(w.at(HANDLER)), Err(Error::NotMapped));
    let n = w.at(BADGED);
    assert_eq!(
        w.s.set_notification(w.at(HANDLER), n),
        Err(Error::NotMapped)
    );
    // The entry and the vector are free for the next driver.
    ok(w.s.copy(w.groups[0], w.at(DEVICE), Rights::ALL));
    ok(w.issue(3, 1, SECOND));
    let again = w.handler(SECOND);
    assert_eq!(w.s.irq_of(again).map(|i| (i.index, i.core)), Some((3, 1)));
    ok(w.s.set_notification(w.at(SECOND), n));
    assert_eq!(w.s.fire(0, 3), Ok(Fired::Delivered(again, Signalled::Kept)));
    w.s.check().unwrap();
}

/// Deleting the capability a handler was issued through is not
/// revoking it: the handler's copy stays, as a thread's copy of its
/// address space does, and whoever issued the device can still take
/// it.
#[test]
fn deleting_the_drivers_capability_leaves_the_handler_to_the_issuer() {
    let mut w = bound();
    let h = w.handler(HANDLER);
    assert_eq!(w.s.delete(w.at(DEVICE), BIG), Ok(Progress::Done));
    w.s.check().unwrap();
    assert!(w.s.irq_of(h).is_some());
    assert!(matches!(w.s.fire(0, 3), Ok(Fired::Delivered(..))));
    assert_eq!(w.s.revoke(w.groups[0], BIG), Ok(Progress::Done));
    w.s.check().unwrap();
    assert_eq!(w.s.irq_of(h), None);
    assert_eq!(w.s.fire(0, 3), Ok(Fired::Refused));
}

#[test]
fn deleting_a_handler_gives_back_its_entry_its_vector_and_its_copies() {
    let mut w = bound();
    let h = w.handler(HANDLER);
    assert!(matches!(w.s.fire(0, 3), Ok(Fired::Delivered(..))));
    assert_eq!(w.s.delete(w.at(HANDLER), BIG), Ok(Progress::Done));
    w.s.check().unwrap();
    assert_eq!(w.s.irq_of(h), None);
    assert_eq!(w.s.fire(0, 3), Ok(Fired::Refused));
    // Nothing of the handler holds the device or the notification:
    // revoking them finds no child but the driver's.
    assert_eq!(w.s.delete(w.at(DEVICE), BIG), Ok(Progress::Done));
    assert_eq!(w.s.delete(w.at(BADGED), BIG), Ok(Progress::Done));
    assert_eq!(w.s.caps_to(obj_of(&w.s, w.groups[0])), 1);
    assert_eq!(w.s.caps_to(w.n), 1);
    // And the memory it was made from is given out again.
    assert_eq!(w.s.delete(root(NTFN), BIG), Ok(Progress::Done));
    assert_eq!(w.s.revoke(root(MEMORY), BIG), Ok(Progress::Done));
    assert_eq!(w.s.caps_to(h), 0);
    ok(w.s.retype(root(MEMORY), Kind::Untyped, 11, &[root(SPARE)]));
    w.s.check().unwrap();
}

/// The memory a handler was made from is taken back with the handler
/// bound and pending: it goes like any other object.
#[test]
fn revoking_the_memory_takes_a_bound_handler() {
    let mut w = bound();
    let h = w.handler(HANDLER);
    assert!(matches!(w.s.fire(0, 3), Ok(Fired::Delivered(..))));
    assert_eq!(w.s.revoke(root(MEMORY), BIG), Ok(Progress::Done));
    w.s.check().unwrap();
    assert_eq!(w.s.cap(w.at(HANDLER)), Ok(None));
    assert_eq!(w.s.irq_of(h), None);
    assert_eq!(w.s.fire(0, 3), Ok(Fired::Refused));
    assert_eq!(w.s.caps_to(obj_of(&w.s, w.groups[0])), 2);
}

/// A copy of the handler's capability is the same handler; one that
/// may only be read answers nothing.
#[test]
fn a_handler_is_answered_only_with_the_write_right() {
    let mut w = bound();
    ok(w.s.copy(w.at(HANDLER), w.at(THIRD), Rights::READ));
    assert!(matches!(w.s.fire(0, 3), Ok(Fired::Delivered(..))));
    assert_eq!(w.s.ack(w.at(THIRD)), Err(Error::NoRights));
    let n = w.at(BADGED);
    assert_eq!(w.s.set_notification(w.at(THIRD), n), Err(Error::NoRights));
    assert_eq!(w.s.ack(w.at(BADGED)), Err(Error::WrongKind));
    // Deleting one of two capabilities unbinds nothing.
    assert_eq!(w.s.delete(w.at(THIRD), BIG), Ok(Progress::Done));
    assert!(w.s.irq_of(w.handler(HANDLER)).is_some());
    assert_eq!(w.s.ack(w.at(HANDLER)), Ok(false));
    w.s.check().unwrap();
}
