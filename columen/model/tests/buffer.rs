//! A thread's message buffer (kernel spec §6.1.3): which frame can be
//! one, what holding it means for the frame, and how it is lost.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use columen_model::{Access, Error, Kind, ObjId, Progress, Rights, SlotRef, State, Wait, Waited};

type S = State<24, 16>;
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
fn obj(s: &S, index: u16) -> ObjId {
    s.cap(root(index)).unwrap().unwrap().obj
}

const U: SlotRef = S::BOOT_UNTYPED_SLOT;
const THREAD: u16 = 2;
const FRAME: u16 = 3;
const OTHER: u16 = 4;
const SPACE: u16 = 5;
const TABLE: u16 = 6;
const GRANT: u16 = 7;
const BELL: u16 = 8;
const FREE: [u16; 2] = [9, 10];
const TIME: u16 = 11;

/// A thread, two frames, an address space with its table, the root
/// task's grant and a notification.
fn world() -> S {
    let mut s = S::boot_with_sched(20).unwrap();
    ok(s.retype(U, Kind::Thread, 0, &[root(THREAD)]));
    ok(s.retype(U, Kind::Frame, 0, &[root(FRAME), root(OTHER)]));
    ok(s.retype(U, Kind::AddressSpace, 0, &[root(SPACE)]));
    ok(s.retype(U, Kind::PageTable, 0, &[root(TABLE)]));
    ok(s.map_table(root(TABLE), root(SPACE)));
    ok(s.move_cap(S::exec_grant_slot(), root(GRANT)));
    ok(s.retype(U, Kind::Notification, 0, &[root(BELL)]));
    s.check().unwrap();
    s
}

fn writers(s: &S, frame: ObjId) -> u32 {
    s.frame_writers(frame).unwrap()
}

#[test]
fn a_buffer_is_the_threads_own_copy_and_counts_as_a_mapping_to_write() {
    let mut s = world();
    let (t, f, g) = (obj(&s, THREAD), obj(&s, FRAME), obj(&s, OTHER));
    assert_eq!(s.thread_buffer(t), None);
    ok(s.set_buffer(root(THREAD), root(FRAME)));
    s.check().unwrap();
    assert_eq!(s.thread_buffer(t), Some(f));
    assert_eq!(writers(&s, f), 1);

    // The kernel writes it: never sealed, never run.
    assert_eq!(s.seal(root(FRAME)), Err(Error::MappingConflict));
    ok(s.bind_grant(root(GRANT), root(SPACE), root(FREE[0])));
    assert_eq!(
        s.map(root(FRAME), root(SPACE), Access::Exec, Some(root(FREE[0]))),
        Err(Error::MappingConflict)
    );
    // The program maps it where it likes, to read and to write.
    ok(s.map(root(FRAME), root(SPACE), Access::Write, None));
    assert_eq!(writers(&s, f), 2);
    s.check().unwrap();

    // Another frame takes its place; the first is as it was before.
    ok(s.set_buffer(root(THREAD), root(OTHER)));
    s.check().unwrap();
    assert_eq!(s.thread_buffer(t), Some(g));
    assert_eq!((writers(&s, f), writers(&s, g)), (1, 1));
    ok(s.unmap(root(FRAME)));
    ok(s.seal(root(FRAME)));
    // The same frame again is the same buffer.
    ok(s.set_buffer(root(THREAD), root(OTHER)));
    assert_eq!(writers(&s, g), 1);
    s.check().unwrap();
}

#[test]
fn only_ordinary_writable_memory_of_one_page_is_a_buffer() {
    let s = world();
    let refused = |mut w: S, thread: SlotRef, frame: SlotRef, want: Error| {
        let before = w.clone();
        assert_eq!(w.set_buffer(thread, frame), Err(want));
        assert!(w == before, "a refused call changed something");
    };
    // The rights: write on the thread, read and write on the frame.
    let mut w = s.clone();
    ok(w.copy(root(THREAD), root(FREE[0]), Rights::READ));
    refused(w, root(FREE[0]), root(FRAME), Error::NoRights);
    for rights in [Rights::READ, Rights::WRITE] {
        let mut w = s.clone();
        ok(w.copy(root(FRAME), root(FREE[0]), rights));
        refused(w, root(THREAD), root(FREE[0]), Error::NoRights);
    }
    // The kinds.
    refused(s.clone(), root(FRAME), root(FRAME), Error::WrongKind);
    refused(s.clone(), root(THREAD), root(SPACE), Error::WrongKind);
    refused(s.clone(), root(THREAD), root(FREE[0]), Error::EmptySlot);
    // A larger frame.
    let mut w = s.clone();
    ok(w.retype(U, Kind::Frame, 13, &[root(FREE[0])]));
    refused(w, root(THREAD), root(FREE[0]), Error::WrongKind);
    // Sealed.
    let mut w = s.clone();
    ok(w.seal(root(FRAME)));
    refused(w, root(THREAD), root(FRAME), Error::Sealed);
    // Mapped to run, through any capability to it.
    let mut w = s.clone();
    ok(w.bind_grant(root(GRANT), root(SPACE), root(FREE[0])));
    ok(w.copy(root(FRAME), root(FREE[1]), Rights::ALL));
    ok(w.map(
        root(FREE[1]),
        root(SPACE),
        Access::Exec,
        Some(root(FREE[0])),
    ));
    refused(w, root(THREAD), root(FRAME), Error::MappingConflict);
    // The page the kernel publishes.
    let w = s.clone().with_published().unwrap();
    let page = w.published().unwrap();
    let at = (0..16u16)
        .map(root)
        .find(|r| w.cap(*r).unwrap().is_some_and(|c| c.obj == page))
        .unwrap();
    refused(w, root(THREAD), at, Error::NoRights);
}

#[test]
fn a_devices_memory_is_no_buffer() {
    let mut s = S::boot_with_device(20, 16).unwrap();
    ok(s.retype(U, Kind::Thread, 0, &[root(THREAD)]));
    ok(s.retype(S::device_untyped_slot(), Kind::Frame, 0, &[root(FRAME)]));
    let before = s.clone();
    assert_eq!(
        s.set_buffer(root(THREAD), root(FRAME)),
        Err(Error::WrongKind)
    );
    assert!(s == before);
}

#[test]
fn a_buffer_goes_with_a_revoke_a_delete_and_its_thread() {
    // A revoke from above takes the thread's copy and the count.
    let mut s = world();
    let (t, f) = (obj(&s, THREAD), obj(&s, FRAME));
    ok(s.copy(
        root(FRAME),
        root(FREE[0]),
        Rights::READ.union(Rights::WRITE),
    ));
    ok(s.set_buffer(root(THREAD), root(FREE[0])));
    assert_eq!(s.revoke(root(FRAME), BIG), Ok(Progress::Done));
    s.check().unwrap();
    assert_eq!(s.thread_buffer(t), None);
    assert_eq!(writers(&s, f), 0);
    ok(s.seal(root(FRAME)));

    // Deleting the capability it was set through does not: the thread's
    // copy is the thread's.
    let mut s = world();
    ok(s.copy(
        root(FRAME),
        root(FREE[0]),
        Rights::READ.union(Rights::WRITE),
    ));
    ok(s.set_buffer(root(THREAD), root(FREE[0])));
    assert_eq!(s.delete(root(FREE[0]), BIG), Ok(Progress::Done));
    s.check().unwrap();
    assert_eq!(s.thread_buffer(t), Some(f));
    assert_eq!(writers(&s, f), 1);

    // The thread's end gives the frame back to its owner, uncounted.
    assert_eq!(s.delete(root(THREAD), BIG), Ok(Progress::Done));
    s.check().unwrap();
    assert_eq!(writers(&s, f), 0);
    ok(s.seal(root(FRAME)));

    // The last capability to the frame may be the thread's: the frame
    // lives while the thread has it, and goes with the thread.
    let mut s = world();
    ok(s.set_buffer(root(THREAD), root(FRAME)));
    assert_eq!(s.delete(root(FRAME), BIG), Ok(Progress::Done));
    s.check().unwrap();
    assert_eq!(s.thread_buffer(t), Some(f));
    assert_eq!(s.delete(root(THREAD), BIG), Ok(Progress::Done));
    s.check().unwrap();
    assert_eq!(s.frame_writers(f), None, "the frame is gone");
}

/// Review finding C47-1's rule for the buffer: setting it on a thread
/// that waits ends the wait. Losing it does not: what the thread can
/// then not take is judged where it is met.
#[test]
fn setting_a_buffer_ends_a_wait_and_losing_one_does_not() {
    let mut s = world();
    let t = obj(&s, THREAD);
    ok(s.copy(
        root(FRAME),
        root(FREE[0]),
        Rights::READ.union(Rights::WRITE),
    ));
    ok(s.set_buffer(root(THREAD), root(FREE[0])));
    // It runs, so it can wait.
    ok(s.retype(U, Kind::SchedContext, 0, &[root(TIME)]));
    ok(s.set_space(root(THREAD), root(SPACE)));
    ok(s.bind_sched(root(THREAD), root(TIME)));
    ok(s.configure_sched(S::sched_control_slot(), root(TIME), true));
    ok(s.resume(root(THREAD)));
    assert_eq!(s.wait_on(t, root(BELL)), Ok(Waited::Waits));
    assert!(matches!(s.wait_of(t), Some(Wait::Notified { .. })));
    assert_eq!(s.revoke(root(FRAME), BIG), Ok(Progress::Done));
    s.check().unwrap();
    assert_eq!(s.thread_buffer(t), None);
    assert!(matches!(s.wait_of(t), Some(Wait::Notified { .. })));

    ok(s.set_buffer(root(THREAD), root(OTHER)));
    s.check().unwrap();
    assert_eq!(s.wait_of(t), None);
    assert_eq!(s.answer(t), Some(Err(Error::Cancelled)));
}
