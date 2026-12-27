//! The ledger of the root task, over a kernel that keeps nothing but
//! which slots of the grants' CNode are full, and can be told to
//! refuse.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects,
    missing_docs
)]

use columen_abi::{Error as Status, MessageInfo, Method, Rights, SlotAddr, Transfer};
use columen_root_task::grants::{Grants, What, MOST_GRANTS};
use columen_rt::cap::{Cap, Endpoint, ExecGrant, Frame, Kernel, Untyped};
use columen_rt::ipc::{Heard, Message, Served};
use columen_rt::memory::Untypeds;
use columen_rt::{Error, Gate, Registers};
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;

const CNODE: u32 = 40;

#[derive(Default)]
struct Small {
    full: RefCell<BTreeSet<u64>>,
    calls: RefCell<Vec<(Method, u64, u64)>>,
    /// Refuse this method on this slot, once.
    refuse: Cell<Option<(Method, u64)>>,
    /// How often a revoke still asks to be made again.
    slow: Cell<u32>,
}

impl Gate for Small {
    fn enter(&self, r: &mut Registers) {
        r.trap = 0;
        let Some(method) = MessageInfo::from_raw(r.info).and_then(|i| Method::from_raw(i.label()))
        else {
            return;
        };
        // The slot each of these fills or empties, by its index in
        // the grants' CNode.
        let slot = match method {
            Method::CNodeCopyOwner => r.words[1],
            Method::CNodeRevoke | Method::CNodeDelete => r.words[0],
            Method::UntypedRetype => within(r.words[2]),
            Method::ExecGrantEndorse => within(r.words[1]),
            other => panic!("{}", other.name()),
        };
        self.calls.borrow_mut().push((method, slot, r.words[2]));
        if self.refuse.get() == Some((method, slot)) {
            self.refuse.set(None);
            r.trap = u64::from(Status::RevokeInProgress.raw());
            return;
        }
        let mut full = self.full.borrow_mut();
        match method {
            Method::CNodeRevoke if self.slow.get() != 0 => {
                self.slow.set(self.slow.get() - 1);
                r.trap = u64::from(Status::Preempted.raw());
            }
            Method::CNodeRevoke => assert!(full.contains(&slot)),
            Method::CNodeDelete => assert!(full.remove(&slot)),
            _ => assert!(full.insert(slot), "a slot filled twice"),
        }
    }
}

fn within(raw: u64) -> u64 {
    (1..128)
        .find(|n| SlotAddr::within(CNODE, *n).unwrap().raw() == raw)
        .map(u64::from)
        .expect("a slot of the grants' CNode")
}

fn root(n: u32) -> SlotAddr {
    SlotAddr::root(n)
}

#[test]
fn one_cells_grants_are_taken_and_no_others() {
    let gate = Small::default();
    let k = Kernel::new(&gate);
    let mut grants = Grants::over(CNODE).unwrap();
    let endpoint: Cap<Endpoint> = Cap::at(root(9));
    let frame: Cap<Frame> = Cap::at(root(10));
    let exec: Cap<ExecGrant> = Cap::at(root(11));
    let memory = Untypeds::of(Cap::<Untyped>::at(root(12)), 30);

    // The memory is given first and is to be taken last.
    grants.give_memory(&k, 1, &memory, 20).unwrap();
    let given = grants.give(&k, 1, endpoint, Rights::WRITE).unwrap();
    assert_eq!(given.slot(), SlotAddr::within(CNODE, 2).unwrap());
    grants.give(&k, 2, endpoint, Rights::WRITE).unwrap();
    grants.give_ticket(&k, 1, exec, frame).unwrap();
    // The grant's own capability has the owner's right, and the
    // ledger says what the cell can have of it.
    let own = Rights::WRITE.union(Rights::REVOKE);
    assert_eq!(
        gate.calls.borrow()[1],
        (Method::CNodeCopyOwner, 2, u64::from(own.raw()))
    );
    let rows: Vec<_> = grants.of(1).collect();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].what, What::Memory(20));
    assert_eq!(
        (rows[1].what, rows[1].rights),
        (What::Copy(root(9)), Rights::WRITE)
    );
    assert_eq!(rows[2].what, What::Ticket(root(10)));

    gate.calls.borrow_mut().clear();
    gate.slow.set(3);
    assert_eq!(grants.take_back(&k, 1), Ok(3));
    let calls: Vec<_> = gate.calls.borrow().iter().map(|c| (c.0, c.1)).collect();
    use Method::{CNodeDelete as D, CNodeRevoke as R};
    assert_eq!(
        calls,
        [
            (R, 2),
            (R, 2),
            (R, 2),
            (R, 2),
            (D, 2),
            (D, 4),
            (R, 1),
            (D, 1)
        ]
    );
    assert_eq!(grants.of(1).count(), 0);
    assert_eq!(grants.of(2).count(), 1);
    assert_eq!(*gate.full.borrow(), BTreeSet::from([3]));
    assert_eq!(grants.take_back(&k, 1), Ok(0));
}

#[test]
fn what_was_refused_is_not_in_the_ledger_and_what_stayed_is() {
    let gate = Small::default();
    let k = Kernel::new(&gate);
    let mut grants = Grants::over(CNODE).unwrap();
    let endpoint: Cap<Endpoint> = Cap::at(root(9));
    let no = Err(Error::Kernel(Status::RevokeInProgress));

    gate.refuse.set(Some((Method::CNodeCopyOwner, 1)));
    let refused = grants.give(&k, 1, endpoint, Rights::READ).map(|_| ());
    assert_eq!(refused, no);
    assert_eq!(grants.of(1).count(), 0);
    // Its slot is free again.
    grants.give(&k, 1, endpoint, Rights::READ).unwrap();
    grants.give(&k, 1, endpoint, Rights::READ).unwrap();
    assert_eq!(*gate.full.borrow(), BTreeSet::from([1, 2]));

    for method in [Method::CNodeRevoke, Method::CNodeDelete] {
        gate.refuse.set(Some((method, 2)));
        assert_eq!(grants.take_back(&k, 1).map(|_| ()), no);
        assert_eq!(grants.of(1).map(|r| r.slot).collect::<Vec<_>>(), [2]);
    }
    assert_eq!(grants.take_back(&k, 1), Ok(1));
    assert!(gate.full.borrow().is_empty());
}

#[test]
fn a_full_ledger_gives_nothing() {
    let gate = Small::default();
    let k = Kernel::new(&gate);
    let mut grants = Grants::over(CNODE).unwrap();
    let endpoint: Cap<Endpoint> = Cap::at(root(9));
    // More times than the CNode has slots for: what is taken back can
    // be given again.
    for _ in 0..3 {
        for n in 0..MOST_GRANTS {
            let cell = u64::try_from(n % 3).unwrap();
            grants.give(&k, cell, endpoint, Rights::READ).unwrap();
        }
        let made = gate.calls.borrow().len();
        assert_eq!(
            grants.give(&k, 1, endpoint, Rights::READ).map(|_| ()),
            Err(Error::NoSlot)
        );
        assert_eq!(gate.calls.borrow().len(), made);
        for cell in 0..3 {
            grants.take_back(&k, cell).unwrap();
        }
        assert!(gate.full.borrow().is_empty());
    }
}

/// An answer that was to hand a grant over and did not leaves neither
/// a row nor a full slot (review finding C-RT-4).
#[test]
fn what_an_answer_did_not_hand_over_was_not_given() {
    let gate = Small::default();
    let k = Kernel::new(&gate);
    let mut grants = Grants::over(CNODE).unwrap();
    let endpoint: Cap<Endpoint> = Cap::at(root(9));
    grants.give(&k, 1, endpoint, Rights::READ).unwrap();
    let late = || Err(Error::Kernel(Status::TimedOut));
    let come = || Ok(Heard::Notified(1));
    for (heard, replied, caps_kept, stays) in [
        (come(), false, false, true),
        (come(), true, true, false),
        (late(), true, false, true),
        (late(), true, true, false),
        (late(), false, false, false),
    ] {
        let gift = grants.give(&k, 1, endpoint, Rights::READ).unwrap();
        // The same slot each time: it was free again.
        assert_eq!(gift.slot(), SlotAddr::within(CNODE, 2).unwrap());
        let caps = [
            (gift.slot(), Transfer::Copy(Rights::READ)),
            // One of the root task's that is no grant: left alone.
            (root(9), Transfer::Copy(Rights::READ)),
        ];
        let answer = Message {
            label: 1,
            words: &[],
            caps: &caps,
        };
        let served = Served {
            heard,
            replied,
            caps_kept,
        };
        grants.settle(&k, &answer, &served).unwrap();
        assert_eq!(grants.of(1).count(), if stays { 2 } else { 1 });
        assert_eq!(gate.full.borrow().len(), grants.of(1).count());
        if stays {
            assert_eq!(grants.undo(&k, gift.slot()), Ok(true));
        }
        assert_eq!(grants.undo(&k, gift.slot()), Ok(false));
        assert_eq!(*gate.full.borrow(), BTreeSet::from([1]));
    }
}
