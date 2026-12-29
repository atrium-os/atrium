//! A thread's root CNode: the capability it holds to it, what ends when
//! that goes, and the destruction of a thread whose copy is the last
//! (kernel spec §3.3, §4.2, §6.1.2; review findings C46-1, C47-1).
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use columen_model::{
    Accept, Error, Give, Kind, ObjId, Progress, Rights, SlotAddr, SlotRef, State, Wait,
};

const CN: usize = 20;
type S = State<28, CN>;
const BIG: u32 = 1_000_000;

fn slot(cnode: ObjId, index: u16) -> SlotRef {
    SlotRef { cnode, index }
}
fn root(index: u16) -> SlotRef {
    slot(S::ROOT_CNODE, index)
}
const fn own(index: u16) -> SlotAddr {
    SlotAddr { via: None, index }
}
const U: SlotRef = S::BOOT_UNTYPED_SLOT;
// In the root task's CNode: two threads, their address space, untyped
// memory with the endpoint, the Reply object and thread A's home CNode
// made from it, the threads' time, and free slots.
const A: u16 = 2;
const B: u16 = 3;
const SPACE: u16 = 4;
const MEMORY: u16 = 5;
const EP: u16 = 6;
const REPLY: u16 = 7;
const HOME: u16 = 8;
const TIMES: [u16; 2] = [9, 10];
const FREE: [u16; 2] = [11, 12];
// In the home CNode: A's endpoint capability (badge 1), something to
// give, an endpoint capability to receive at, a Reply capability, and
// free slots.
const VIA: u16 = 0;
const GIFT: u16 = 1;
const AT: u16 = 2;
const BY: u16 = 3;
const INTO: u16 = 4;
const SPARE: u16 = 5;

struct W {
    s: Box<S>,
    a: ObjId,
    b: ObjId,
    x: ObjId,
    ep: ObjId,
    reply: ObjId,
}

fn obj(s: &S, r: SlotRef) -> ObjId {
    s.cap(r).unwrap().unwrap().obj
}

/// Thread A has the home CNode as its root, thread B the root task's.
fn world() -> W {
    let mut s = Box::new(S::boot_with_sched(24).unwrap());
    s.retype(U, Kind::Thread, 0, &[root(A), root(B)]).unwrap();
    s.retype(U, Kind::AddressSpace, 0, &[root(SPACE)]).unwrap();
    s.retype(U, Kind::Untyped, 16, &[root(MEMORY)]).unwrap();
    s.retype(root(MEMORY), Kind::Endpoint, 0, &[root(EP)])
        .unwrap();
    s.retype(root(MEMORY), Kind::Reply, 0, &[root(REPLY)])
        .unwrap();
    s.retype(root(MEMORY), Kind::CNode, 0, &[root(HOME)])
        .unwrap();
    let times = TIMES.map(root);
    s.retype(U, Kind::SchedContext, 0, &times).unwrap();
    for (thread, time) in [A, B].into_iter().zip(times) {
        s.set_space(root(thread), root(SPACE)).unwrap();
        s.bind_sched(root(thread), time).unwrap();
        s.configure_sched(S::sched_control_slot(), time, true)
            .unwrap();
        s.resume(root(thread)).unwrap();
    }
    let x = obj(&s, root(HOME));
    let send = Rights::WRITE.union(Rights::GRANT);
    s.mint(root(EP), slot(x, VIA), send, 1).unwrap();
    s.copy(root(SPACE), slot(x, GIFT), Rights::READ).unwrap();
    s.copy(root(EP), slot(x, AT), Rights::READ).unwrap();
    s.copy(root(REPLY), slot(x, BY), Rights::ALL).unwrap();
    assert_eq!(s.set_root(root(A), root(HOME), 0), Ok(Progress::Done));
    assert_eq!(
        s.set_root(root(B), S::ROOT_CNODE_SLOT, 0),
        Ok(Progress::Done)
    );
    s.check().unwrap();
    W {
        a: obj(&s, root(A)),
        b: obj(&s, root(B)),
        ep: obj(&s, root(EP)),
        reply: obj(&s, root(REPLY)),
        x,
        s,
    }
}

impl W {
    /// A calls, through its root.
    fn call(&mut self) -> Result<Progress, Error> {
        let a = self.a;
        self.s.call_at(
            a,
            own(VIA),
            &[(own(GIFT), Give::Copy(Rights::READ))],
            &[own(SPARE)],
            Accept::ANY,
            BIG,
        )
    }
    /// B receives, through its root.
    fn serve(&mut self) -> Result<Progress, Error> {
        let b = self.b;
        self.s
            .recv_at(b, own(EP), own(REPLY), &[own(FREE[1])], Accept::ANY, BIG)
    }
    /// A receives, through its root.
    fn listen(&mut self) -> Result<Progress, Error> {
        let a = self.a;
        self.s
            .recv_at(a, own(AT), own(BY), &[own(INTO)], Accept::ANY, BIG)
    }
}

/// The three ways thread A can be waiting.
type Enter = fn(&mut W);
const WAITS: [(&str, Enter); 3] = [
    ("calling", |w| {
        w.call().unwrap();
        assert!(matches!(w.s.wait_of(w.a), Some(Wait::Calling { .. })));
    }),
    ("receiving", |w| {
        w.listen().unwrap();
        assert!(matches!(w.s.wait_of(w.a), Some(Wait::Receiving { .. })));
    }),
    ("answering", |w| {
        w.call().unwrap();
        w.serve().unwrap();
        assert!(matches!(w.s.wait_of(w.a), Some(Wait::Answering { .. })));
    }),
];

fn cancelled(w: &W, what: &str) {
    assert_eq!(w.s.wait_of(w.a), None, "{what}");
    assert_eq!(w.s.answer(w.a), Some(Err(Error::Cancelled)), "{what}");
    assert_eq!(w.s.waiters(w.ep), 0, "{what}");
    assert_eq!(w.s.held_by(w.reply), None, "{what}");
}

/// The capability a thread holds to its own root CNode.
fn held(s: &S, thread: ObjId) -> Option<columen_model::Cap> {
    s.held_cap(slot(thread, 1))
}

/// `SetRoot` needs to write the thread and to read, write and own the
/// CNode; the thread's copy is a child of the capability it was given,
/// without the owner's right.
#[test]
fn set_root_needs_the_whole_cnode_capability_and_makes_a_child_copy() {
    let parts = [Rights::READ, Rights::WRITE, Rights::REVOKE];
    let all = Rights::READ.union(Rights::WRITE).union(Rights::REVOKE);
    for bits in 0u8..8 {
        let mut mask = Rights::GRANT;
        for (i, part) in parts.iter().enumerate() {
            if bits & (1 << i) != 0 {
                mask = mask.union(*part);
            }
        }
        let mut w = world();
        w.s.copy_owner(root(HOME), root(FREE[0]), mask).unwrap();
        let before = w.s.clone();
        let r = w.s.set_root(root(B), root(FREE[0]), BIG);
        if mask.contains(all) {
            assert_eq!(r, Ok(Progress::Done));
            assert_eq!(w.s.thread_root(w.b), Some(w.x));
            let cap = held(&w.s, w.b).unwrap();
            assert!(!cap.rights.contains(Rights::REVOKE));
        } else {
            assert_eq!(r, Err(Error::NoRights), "{mask:?}");
            assert!(w.s == before);
        }
        w.s.check().unwrap();
    }
    // The thread capability must allow writing; the other must be a
    // CNode capability.
    let mut w = world();
    w.s.copy(root(B), root(FREE[0]), Rights::READ).unwrap();
    let before = w.s.clone();
    assert_eq!(
        w.s.set_root(root(FREE[0]), root(HOME), BIG),
        Err(Error::NoRights)
    );
    assert_eq!(
        w.s.set_root(root(B), root(SPACE), BIG),
        Err(Error::WrongKind)
    );
    assert_eq!(
        w.s.set_root(root(B), root(FREE[1]), BIG),
        Err(Error::EmptySlot)
    );
    assert!(w.s == before);

    // A child: revoking the capability it was made from takes it, and
    // deleting that capability does not.
    let mut w = world();
    w.s.copy_owner(root(HOME), root(FREE[0]), Rights::ALL)
        .unwrap();
    w.s.set_root(root(B), root(FREE[0]), BIG).unwrap();
    let mut gone = w.s.clone();
    assert_eq!(gone.revoke(root(FREE[0]), BIG), Ok(Progress::Done));
    assert_eq!(gone.thread_root(w.b), None);
    // Thread A's came from the other capability and stays.
    assert_eq!(gone.thread_root(w.a), Some(w.x));
    gone.check().unwrap();
    assert_eq!(w.s.delete(root(FREE[0]), BIG), Ok(Progress::Done));
    assert_eq!(w.s.thread_root(w.b), Some(w.x));
    w.s.check().unwrap();
}

/// A thread names slots from its root CNode, and one without a root
/// names nothing.
#[test]
fn a_thread_calls_and_receives_through_its_root() {
    let mut w = world();
    assert_eq!(w.call(), Ok(Progress::Done));
    assert_eq!(w.serve(), Ok(Progress::Done));
    assert_eq!(w.s.answer(w.b), Some(Ok(1)));
    assert!(w.s.cap(root(FREE[1])).unwrap().is_some());
    let gift = [(slot(w.x, GIFT), Give::Copy(Rights::READ))];
    assert_eq!(
        w.s.reply(root(REPLY), &gift),
        Ok(columen_model::Answered::Whole)
    );
    assert!(w.s.cap(slot(w.x, SPARE)).unwrap().is_some());
    w.s.check().unwrap();

    let mut w = world();
    assert_eq!(w.s.revoke(root(HOME), BIG), Ok(Progress::Done));
    assert_eq!(w.s.thread_root(w.a), None);
    let before = w.s.clone();
    assert_eq!(w.call(), Err(Error::NotConfigured));
    assert_eq!(w.listen(), Err(Error::NotConfigured));
    assert!(w.s == before);
}

/// Review finding C47-1: giving a waiting thread another root, or
/// another address space, ends its wait. What it named, it named from
/// the old root.
#[test]
fn setting_the_root_or_the_space_of_a_waiting_thread_ends_its_wait() {
    for (name, enter) in WAITS {
        // The same root again is still a new root.
        let mut w = world();
        enter(&mut w);
        assert_eq!(w.s.set_root(root(A), root(HOME), BIG), Ok(Progress::Done));
        cancelled(&w, name);
        assert_eq!(w.s.thread_root(w.a), Some(w.x));
        w.s.check().unwrap();

        let mut w = world();
        enter(&mut w);
        assert_eq!(w.s.set_space(root(A), root(SPACE)), Ok(()));
        cancelled(&w, name);
        w.s.check().unwrap();

        // A refused call ends nothing.
        let mut w = world();
        enter(&mut w);
        w.s.copy(root(HOME), root(FREE[0]), Rights::READ).unwrap();
        let before = w.s.clone();
        assert_eq!(
            w.s.set_root(root(A), root(FREE[0]), BIG),
            Err(Error::NoRights)
        );
        assert_eq!(w.s.set_space(root(A), root(HOME)), Err(Error::WrongKind));
        assert!(w.s == before, "{name}");
    }
}

/// The same for a thread that had no root when it began to wait. (No
/// cell's thread can: this is the model's direct form of a call, whose
/// slots the kernel is taken to have found already.)
#[test]
fn a_first_root_ends_a_wait_too() {
    let mut w = world();
    assert_eq!(w.s.revoke(S::ROOT_CNODE_SLOT, BIG), Ok(Progress::Done));
    assert_eq!(w.s.thread_root(w.b), None);
    let (b, via) = (w.b, slot(w.x, VIA));
    assert_eq!(
        w.s.call(b, via, &[], &[], Accept::ANY, BIG),
        Ok(Progress::Done)
    );
    assert!(w.s.wait_of(w.b).is_some());
    assert_eq!(
        w.s.set_root(root(B), S::ROOT_CNODE_SLOT, 0),
        Ok(Progress::Done)
    );
    assert_eq!(w.s.wait_of(w.b), None);
    assert_eq!(w.s.answer(w.b), Some(Err(Error::Cancelled)));
    assert_eq!(w.s.waiters(w.ep), 0);
    w.s.check().unwrap();
}

/// A thread that loses its root CNode can no longer name the slot it
/// revokes through: its revoke is given up in that step, as when it
/// loses its address space.
#[test]
fn losing_the_root_gives_up_a_revoke() {
    let mut w = world();
    let a = w.a;
    assert_eq!(w.s.revoke_as(a, root(EP), 1), Ok(Progress::Preempted));
    assert_eq!(w.s.revoker(root(EP)), Some(a));
    assert_eq!(w.s.revoke(root(HOME), BIG), Ok(Progress::Done));
    assert_eq!(w.s.thread_root(a), None);
    assert_eq!(w.s.revoker(root(EP)), None);
    assert_eq!(w.s.is_revoking(root(EP)), Ok(false));
    w.s.check().unwrap();
}

/// A thread that loses its root CNode, or its address space, waits no
/// longer: the wait ends in the step that takes the capability.
#[test]
fn losing_the_root_or_the_space_ends_a_wait() {
    for (name, enter) in WAITS {
        // The capability the root was made from is revoked.
        let mut w = world();
        enter(&mut w);
        assert_eq!(w.s.revoke(root(HOME), BIG), Ok(Progress::Done));
        assert_eq!(w.s.thread_root(w.a), None);
        cancelled(&w, name);
        w.s.check().unwrap();

        // The address space is revoked. (B loses its own too.)
        let mut w = world();
        enter(&mut w);
        assert_eq!(w.s.revoke(root(SPACE), BIG), Ok(Progress::Done));
        assert_eq!(w.s.thread_space(w.a), None);
        cancelled(&w, name);
        w.s.check().unwrap();

        // The thread's copy is the last capability to the CNode, and a
        // revoke higher up takes it a step at a time: the wait ends
        // with the step that makes it a zombie, not with the last.
        let mut w = world();
        enter(&mut w);
        assert_eq!(w.s.delete(root(HOME), BIG), Ok(Progress::Done));
        assert_eq!(w.s.thread_root(w.a), Some(w.x));
        assert!(w.s.wait_of(w.a).is_some(), "{name}");
        let mut rounds = 0;
        loop {
            let rootless = w.s.thread_root(w.a).is_none();
            let r = w.s.revoke(root(MEMORY), 1).unwrap();
            w.s.check().unwrap();
            // Never a wait without a root.
            assert!(w.s.thread_root(w.a).is_some() || w.s.wait_of(w.a).is_none());
            assert!(!rootless || w.s.thread_root(w.a).is_none());
            rounds += 1;
            assert!(rounds < 200);
            if r == Progress::Done {
                break;
            }
        }
        assert_eq!(w.s.wait_of(w.a), None);
        assert_eq!(w.s.object_kind(w.x), None);
        // The thread itself is still there, with no root.
        assert_eq!(w.s.object_kind(w.a), Some(Kind::Thread));
        assert_eq!(held(&w.s, w.a), None);
    }
}

fn until_done(w: &mut W, mut step: impl FnMut(&mut S) -> Result<Progress, Error>) -> usize {
    let mut rounds = 0;
    loop {
        let r = step(&mut w.s).unwrap();
        w.s.check().unwrap();
        rounds += 1;
        assert!(rounds < 200, "never done");
        if r == Progress::Done {
            return rounds;
        }
    }
}

/// A thread whose copy is the last capability to its root CNode is
/// destroyed in steps, by whoever deletes it: it stops being a thread
/// in the first, and the CNode is emptied in the rest.
#[test]
fn a_thread_that_holds_the_last_capability_to_its_root_is_destroyed_in_steps() {
    for (name, enter) in WAITS {
        let mut w = world();
        enter(&mut w);
        w.s.delete(root(HOME), BIG).unwrap();
        w.s.check().unwrap();

        assert_eq!(w.s.delete(root(A), 1), Ok(Progress::Preempted));
        w.s.check().unwrap();
        assert_eq!(w.s.is_zombie(root(A)), Ok(true));
        assert!(!w.s.can_run(w.a));
        assert_eq!(w.s.thread_root(w.a), None);
        assert_eq!(w.s.thread_space(w.a), None);
        assert_eq!(w.s.wait_of(w.a), None, "{name}");
        assert_eq!(w.s.waiters(w.ep), 0);
        assert_eq!(w.s.held_by(w.reply), None);
        // Its time is free for another thread.
        assert_eq!(w.s.unbind_sched(root(TIMES[0])), Err(Error::NotMapped));
        // Nothing can be done with the zombie but finish.
        assert_eq!(w.s.resume(root(A)), Err(Error::EmptySlot));
        assert_eq!(
            w.s.set_root(root(A), S::ROOT_CNODE_SLOT, BIG),
            Err(Error::EmptySlot)
        );

        // The CNode was made from other memory than the thread, so the
        // thread's deleter does not empty it: it is set aside for
        // whoever takes that memory back (review finding C50-5).
        let rounds = until_done(&mut w, |s| s.delete(root(A), 1));
        assert!(rounds <= 4, "{rounds}");
        assert_eq!(w.s.object_kind(w.a), None);
        assert_eq!(w.s.object_kind(w.x), Some(Kind::CNode));
        assert_eq!(w.s.cap(root(A)), Ok(None));
        assert!(!w.s.is_quiescent());
        let rounds = until_done(&mut w, |s| s.revoke(root(MEMORY), 1));
        // One step for each slot of the CNode and a few around them.
        assert!(rounds > CN && rounds <= 2 * CN + 12, "{rounds}");
        assert_eq!(w.s.object_kind(w.x), None);
        assert!(w.s.is_quiescent());
    }

    // With another capability to the CNode left, one step is enough.
    let mut w = world();
    assert_eq!(w.s.delete(root(A), 1), Ok(Progress::Done));
    assert_eq!(w.s.object_kind(w.a), None);
    assert_eq!(w.s.object_kind(w.x), Some(Kind::CNode));
    w.s.check().unwrap();
}

/// A thread and its root CNode can come to hold the last capability to
/// each other. Nobody can name either, but the memory is not lost: a
/// revoke of the untyped memory they were made from takes both.
#[test]
fn a_thread_and_its_root_that_hold_each_other_go_with_their_memory() {
    const T: u16 = 6;
    let mut w = world();
    let x = w.x;
    w.s.retype(root(MEMORY), Kind::Thread, 0, &[slot(x, T)])
        .unwrap();
    let t = obj(&w.s, slot(x, T));
    w.s.set_root(slot(x, T), root(HOME), BIG).unwrap();
    // A's copy goes, then the root task's.
    w.s.set_root(root(A), S::ROOT_CNODE_SLOT, BIG).unwrap();
    assert_eq!(w.s.delete(root(HOME), BIG), Ok(Progress::Done));
    w.s.check().unwrap();
    assert_eq!(w.s.caps_to(x), 1);
    assert_eq!(w.s.caps_to(t), 1);
    assert_eq!(w.s.thread_root(t), Some(x));

    let rounds = until_done(&mut w, |s| s.revoke(root(MEMORY), 1));
    assert!(rounds <= CN + 16, "{rounds}");
    assert_eq!(w.s.object_kind(t), None);
    assert_eq!(w.s.object_kind(x), None);
    assert!(w.s.is_quiescent());
    // All of the memory is back.
    assert_eq!(
        w.s.retype(root(MEMORY), Kind::Untyped, 13, &[root(HOME)]),
        Ok(())
    );
    w.s.check().unwrap();
}

/// `SetRoot` over a root that was the last capability to its CNode
/// destroys that CNode, a step for a unit of budget; the thread has no
/// root from the first step until the call succeeds.
#[test]
fn replacing_a_root_that_was_the_last_capability_takes_steps() {
    for (name, enter) in WAITS {
        let mut w = world();
        enter(&mut w);
        w.s.delete(root(HOME), BIG).unwrap();
        assert_eq!(
            w.s.set_root(root(A), S::ROOT_CNODE_SLOT, 1),
            Ok(Progress::Preempted)
        );
        w.s.check().unwrap();
        assert_eq!(w.s.thread_root(w.a), None);
        cancelled(&w, name);
        // Without a root it names nothing.
        assert_eq!(w.call(), Err(Error::NotConfigured));
        let rounds = until_done(&mut w, |s| s.set_root(root(A), S::ROOT_CNODE_SLOT, 1));
        assert!(rounds <= CN + 8, "{rounds}");
        assert_eq!(w.s.thread_root(w.a), Some(S::ROOT_CNODE));
        assert_eq!(w.s.object_kind(w.x), None);
        assert!(w.s.is_quiescent());
        assert!(w.s.can_run(w.a));
    }
    // A first root, and a root that is not the last capability, are
    // set in the one call: nothing is destroyed, so nothing is paid.
    let mut w = world();
    assert_eq!(
        w.s.set_root(root(A), S::ROOT_CNODE_SLOT, 0),
        Ok(Progress::Done)
    );
    assert_eq!(w.s.thread_root(w.a), Some(S::ROOT_CNODE));
    w.s.check().unwrap();
}

/// A thread can give up the root CNode that holds the last capability
/// to itself. Only the thread itself can name that capability, so it
/// is its own doing: it goes with the CNode, or, if the budget ran out,
/// stays without a root until whoever owns the memory takes it back.
#[test]
fn a_thread_whose_last_capability_is_in_the_root_it_gives_up_goes_with_it() {
    let start = || {
        let mut w = world();
        w.s.move_cap(root(A), slot(w.x, SPARE)).unwrap();
        w.s.delete(root(HOME), BIG).unwrap();
        w.s.check().unwrap();
        w
    };
    let mut w = start();
    let me = slot(w.x, SPARE);
    // The call that destroys the earlier root says `Preempted` even
    // when it finished: the call made again would set the new root,
    // and here finds no thread to set it for.
    assert_eq!(
        w.s.set_root(me, S::ROOT_CNODE_SLOT, BIG),
        Ok(Progress::Preempted)
    );
    w.s.check().unwrap();
    assert_eq!(
        w.s.set_root(me, S::ROOT_CNODE_SLOT, BIG),
        Err(Error::InvalidSlot)
    );
    // The CNode is gone. What is left of the thread, which was made
    // from other memory, is set aside: no thread any more, and nothing
    // names it until that memory is taken back.
    assert_eq!(w.s.object_kind(w.x), None);
    assert_eq!(w.s.object_kind(w.a), Some(Kind::Thread));
    assert!(!w.s.can_run(w.a) && w.s.thread_root(w.a).is_none());
    assert!(!w.s.is_quiescent());
    until_done(&mut w, |s| s.revoke(U, 1));
    assert_eq!(w.s.object_kind(w.a), None);

    let mut w = start();
    assert_eq!(
        w.s.set_root(me, S::ROOT_CNODE_SLOT, 3),
        Ok(Progress::Preempted)
    );
    w.s.check().unwrap();
    assert_eq!(w.s.thread_root(w.a), None);
    assert!(!w.s.is_quiescent());
    // Its slots are in a CNode that is being destroyed.
    assert_eq!(
        w.s.set_root(me, S::ROOT_CNODE_SLOT, BIG),
        Err(Error::InvalidSlot)
    );
    until_done(&mut w, |s| s.revoke(root(MEMORY), 1));
    assert_eq!(w.s.object_kind(w.x), None);
    assert_eq!(w.s.object_kind(w.a), Some(Kind::Thread));
    assert!(!w.s.can_run(w.a));
    until_done(&mut w, |s| s.revoke(U, 1));
    assert_eq!(w.s.object_kind(w.a), None);
}

/// A CNode that is destroyed with the last capability to such a thread
/// in it takes the thread into its own destruction, both being made
/// from the same memory. The thread's root CNode, made from other
/// memory, is set aside for whoever takes that memory back.
#[test]
fn a_thread_found_in_a_dying_cnode_joins_its_destruction_and_its_root_is_set_aside() {
    let mut w = world();
    w.s.retype(U, Kind::CNode, 0, &[root(FREE[0])]).unwrap();
    let y = obj(&w.s, root(FREE[0]));
    w.s.move_cap(root(A), slot(y, 3)).unwrap();
    w.s.delete(root(HOME), BIG).unwrap();
    w.call().unwrap();
    w.s.check().unwrap();

    // The thread is made from the same memory as the CNode and goes
    // with it. The thread's root is not, and is set aside.
    let rounds = until_done(&mut w, |s| s.delete(root(FREE[0]), 1));
    assert!(rounds <= 2 * CN + 8, "{rounds}");
    for gone in [w.a, y] {
        assert_eq!(w.s.object_kind(gone), None);
    }
    assert_eq!(w.s.object_kind(w.x), Some(Kind::CNode));
    assert_eq!(w.s.waiters(w.ep), 0);
    assert!(!w.s.is_quiescent());
    until_done(&mut w, |s| s.revoke(root(MEMORY), 1));
    assert_eq!(w.s.object_kind(w.x), None);
    assert!(w.s.is_quiescent());

    // The thread's own capability inside its root CNode, the CNode's
    // last capability inside the thread, and the pair inside a third.
    let mut w = world();
    w.s.retype(U, Kind::CNode, 0, &[root(FREE[0])]).unwrap();
    let y = obj(&w.s, root(FREE[0]));
    w.s.move_cap(root(A), slot(w.x, SPARE)).unwrap();
    w.s.copy_owner(root(HOME), slot(y, 3), Rights::ALL).unwrap();
    w.s.delete(root(HOME), BIG).unwrap();
    w.s.check().unwrap();
    // Deleting the capability in the third CNode leaves the pair
    // holding each other...
    let mut pair = w.s.clone();
    assert_eq!(pair.delete(slot(y, 3), BIG), Ok(Progress::Done));
    pair.check().unwrap();
    assert_eq!(pair.object_kind(w.a), Some(Kind::Thread));
    // ...and a revoke of the memory takes the CNode first or the
    // thread first, whichever it meets.
    let mut w2 = W { s: pair, ..w };
    until_done(&mut w2, |s| s.revoke(root(MEMORY), 1));
    assert_eq!(w2.s.object_kind(w2.x), None);
    // The thread was made from other memory: what is left of it is set
    // aside until that is taken back.
    assert_eq!(w2.s.object_kind(w2.a), Some(Kind::Thread));
    assert!(!w2.s.can_run(w2.a) && !w2.s.is_quiescent());
    until_done(&mut w2, |s| s.revoke(U, 1));
    assert_eq!(w2.s.object_kind(w2.a), None);
}

/// Every operation here against every other, in a long random order,
/// with small budgets so that destructions are left half done: the
/// invariants hold at every step, a refused call changes nothing, and a
/// thread never waits without a root or a space.
#[test]
fn a_random_walk_keeps_roots_and_waits_together() {
    let steps: usize = std::env::var("COLUMEN_FUZZ_STEPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(30_000);
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut next = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    let mut pick = |n: usize| usize::try_from(next(u64::try_from(n).unwrap())).unwrap();
    let mut w = world();
    let fresh = w.s.clone();
    let (mut ok, mut refused, mut zombies, mut cancels, mut met) = (0, 0, 0, 0, 0);
    for step in 0..steps {
        if pick(300) == 0 {
            w.s = fresh.clone();
        }
        let thread = [root(A), root(B), slot(w.x, SPARE), root(FREE[1])][pick(4)];
        let source = [root(HOME), root(FREE[0]), S::ROOT_CNODE_SLOT, root(SPACE)][pick(4)];
        let budget = [0, 1, 1, BIG][pick(4)];
        let who = [w.a, w.b][pick(2)];
        let before = w.s.clone();
        let r = match pick(16) {
            0 | 1 => w.s.set_root(thread, source, budget).map(|_| ()),
            2 => w.s.set_space(thread, root(SPACE)),
            3 | 4 => {
                w.s.call_at(who, own(VIA), &[], &[own(SPARE)], Accept::ANY, BIG)
                    .map(|_| ())
            }
            5 => w.call().map(|_| ()),
            6 => w.serve().map(|_| ()),
            7 => w.listen().map(|_| ()),
            8 => w.s.reply(root(REPLY), &[]).map(|_| ()),
            9 => {
                let target = [root(A), root(B), root(HOME), root(FREE[0]), root(FREE[1])][pick(5)];
                w.s.delete(target, budget).map(|_| ())
            }
            10 => {
                let target = [root(MEMORY), root(HOME), root(FREE[0]), root(SPACE)][pick(4)];
                if pick(3) == 0 {
                    w.s.revoke(target, budget).map(|_| ())
                } else {
                    Err(Error::BadArgument)
                }
            }
            11 => w.s.copy_owner(root(HOME), root(FREE[0]), Rights::ALL),
            12 => {
                let from = [root(A), root(B), slot(w.x, SPARE)][pick(3)];
                let to = [root(A), root(B), slot(w.x, SPARE), root(FREE[1])][pick(4)];
                w.s.move_cap(from, to)
            }
            13 => w.s.resume(thread),
            14 => w.s.suspend(thread),
            _ => w.s.settle(budget).map(|_| ()),
        };
        match r {
            Ok(()) => ok += 1,
            Err(Error::Internal) => panic!("step {step}: internal"),
            Err(_) => {
                refused += 1;
                let sent_away = w.s.waiters(w.ep) < before.waiters(w.ep);
                assert!(
                    w.s == before || sent_away,
                    "step {step}: a refused call changed something"
                );
            }
        }
        if let Err(v) = w.s.check() {
            panic!("step {step}: {v:?}");
        }
        for t in [w.a, w.b] {
            if w.s.object_kind(t) != Some(Kind::Thread) {
                continue;
            }
            let waits = w.s.wait_of(t).is_some();
            assert!(
                !waits || (w.s.thread_space(t).is_some() && w.s.thread_root(t).is_some()),
                "step {step}: waits without a space or a root"
            );
            if matches!(w.s.wait_of(t), Some(Wait::Answering { .. })) {
                met += 1;
            }
            if w.s.answer(t) == Some(Err(Error::Cancelled)) && before.wait_of(t).is_some() {
                cancels += 1;
            }
            if held(&w.s, t).is_some() && w.s.thread_root(t).is_none() {
                zombies += 1;
            }
        }
    }
    // The walk went everywhere it was meant to.
    assert!(ok > steps / 20 && refused > steps / 20, "{ok} {refused}");
    assert!(
        zombies > 0 && cancels > 0 && met > 0,
        "{zombies} {cancels} {met}"
    );
}

/// What a revoke in progress still has to do: the rounds of one step it
/// takes to finish with nobody else doing anything, counted by doing
/// them on a copy.
fn left_to_do(s: &S, through: SlotRef) -> usize {
    assert_eq!(s.is_revoking(through), Ok(true));
    let mut copy = s.clone();
    for rounds in 1..10_000 {
        match copy.revoke(through, 1) {
            Ok(Progress::Done) | Err(_) => return rounds,
            Ok(Progress::Preempted) => {}
        }
    }
    panic!("a revoke that never ends");
}

/// The two ways someone else can still add to a revoke in progress,
/// each bounded, and neither possible once the object in question has
/// begun to be destroyed.
///
/// Nobody begins to wait at an endpoint whose memory is being taken
/// back (review finding C50-4): a thread waiting there when it dies
/// costs the revoke a step, so the number may only fall.
#[test]
fn nobody_joins_the_queue_of_an_endpoint_whose_memory_is_revoked() {
    let mut w = world();
    assert_eq!(w.s.revoke(root(MEMORY), 1), Ok(Progress::Preempted));
    w.s.check().unwrap();
    let mut last = left_to_do(&w.s, root(MEMORY));
    let mut for_the_revoke = 0;
    loop {
        // Whoever still has an endpoint capability is refused, calling
        // or receiving, and nothing changes.
        if w.s.object_kind(w.ep) == Some(Kind::Endpoint) {
            let (a, b) = (w.a, w.b);
            for (t, via) in [(a, own(VIA)), (b, own(EP))] {
                let mut x = w.s.clone();
                let r = x.call_at(t, via, &[], &[], Accept::ANY, BIG);
                assert!(r.is_err(), "{r:?}");
                assert!(x == w.s);
                for_the_revoke += usize::from(r == Err(Error::RevokeInProgress));
                let r = x.recv_at(t, via, own(REPLY), &[], Accept::ANY, BIG);
                assert!(r.is_err(), "{r:?}");
                assert!(x == w.s);
            }
        }
        if w.s.revoke(root(MEMORY), 1) != Ok(Progress::Preempted) {
            break;
        }
        w.s.check().unwrap();
        let now = left_to_do(&w.s, root(MEMORY));
        assert!(now < last, "{last} -> {now}");
        last = now;
    }
    assert_eq!(w.s.object_kind(w.ep), None);
    w.s.check().unwrap();
    // The refusal was the one for a revoke while the caller could
    // otherwise have called.
    assert!(for_the_revoke > 0);
}

/// A thread made from the memory being revoked may hold the last
/// capability to a root CNode made from other memory, or come to hold
/// it when the CNode's other holder deletes its own. Destroying that
/// CNode is not part of the revoke (review finding C50-5): a cell could
/// otherwise have the memory manager pay for trees of CNodes built from
/// memory it is not taking back. The CNode is set aside in a constant
/// number of steps.
#[test]
fn a_root_cnode_from_other_memory_is_not_paid_for_by_whoever_revokes_the_thread() {
    let mut w = world();
    w.s.retype(root(MEMORY), Kind::Thread, 0, &[root(FREE[0])])
        .unwrap();
    w.s.retype(U, Kind::CNode, 0, &[root(FREE[1])]).unwrap();
    let t = obj(&w.s, root(FREE[0]));
    let c = obj(&w.s, root(FREE[1]));
    w.s.set_root(root(FREE[0]), root(FREE[1]), 0).unwrap();
    // Something newer for the first round to remove.
    w.s.retype(root(MEMORY), Kind::Endpoint, 0, &[slot(w.x, SPARE)])
        .unwrap();
    assert_eq!(w.s.revoke(root(MEMORY), 1), Ok(Progress::Preempted));
    assert_eq!(w.s.thread_root(t), Some(c));
    let before = left_to_do(&w.s, root(MEMORY));
    // The other holder gives its capability up: the thread's is the last.
    assert_eq!(w.s.delete(root(FREE[1]), BIG), Ok(Progress::Done));
    w.s.check().unwrap();
    assert_eq!(w.s.thread_root(t), Some(c));
    let after = left_to_do(&w.s, root(MEMORY));
    // The CNode is not the revoke's to empty: setting it aside is three
    // steps, whatever is in it (review finding C50-5).
    assert!(after > before && after <= before + 3, "{before} -> {after}");
    let mut last = after;
    while w.s.revoke(root(MEMORY), 1) == Ok(Progress::Preempted) {
        w.s.check().unwrap();
        let now = left_to_do(&w.s, root(MEMORY));
        assert!(now < last, "{last} -> {now}");
        last = now;
    }
    assert_eq!(w.s.object_kind(t), None);
    // It waits, unusable, for a revoke of the memory it was made from.
    assert_eq!(w.s.object_kind(c), Some(Kind::CNode));
    assert!(!w.s.is_quiescent());
    w.s.check().unwrap();
}
