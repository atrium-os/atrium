//! A destruction finishes only what was made from the same memory as
//! its root (review finding C50-5). Whatever else it would have had to
//! finish is set aside in a slot nobody can name, for whoever takes
//! that memory back.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use columen_model::{Error, Kind, ObjId, Progress, Rights, SlotRef, State};

const CN: usize = 12;
type S = State<24, CN>;
const BIG: u32 = 1_000_000;
const BOOT: SlotRef = S::BOOT_UNTYPED_SLOT;

fn root(index: u16) -> SlotRef {
    SlotRef {
        cnode: S::ROOT_CNODE,
        index,
    }
}
fn slot(cnode: ObjId, index: u16) -> SlotRef {
    SlotRef { cnode, index }
}
fn obj(s: &S, r: SlotRef) -> ObjId {
    s.cap(r).unwrap().unwrap().obj
}

// Two ranges of memory, as a memory manager lends them: `LENT` is the
// one it takes back, `OTHER` belongs to the same cell or to another.
const LENT: u16 = 2;
const OTHER: u16 = 3;
const HOLDER: u16 = 4;
const FREE: [u16; 6] = [5, 6, 7, 8, 9, 10];

/// A CNode from the lent memory, and how many CNodes from the other
/// memory, nested one in the next, with the last capability to the
/// outermost in the lent CNode.
fn world(nested: usize) -> (S, ObjId, Vec<ObjId>) {
    let mut s = S::boot(24).unwrap();
    s.retype(BOOT, Kind::Untyped, 16, &[root(LENT), root(OTHER)])
        .unwrap();
    s.retype(root(LENT), Kind::CNode, 0, &[root(HOLDER)])
        .unwrap();
    let holder = obj(&s, root(HOLDER));
    let mut tree = Vec::new();
    let mut into = slot(holder, 2);
    for _ in 0..nested {
        s.retype(root(OTHER), Kind::CNode, 0, &[root(FREE[0])])
            .unwrap();
        let c = obj(&s, root(FREE[0]));
        // Something in each, so that emptying it is work.
        s.copy(root(OTHER), slot(c, 1), Rights::READ).unwrap();
        s.move_cap(root(FREE[0]), into).unwrap();
        tree.push(c);
        into = slot(c, 5);
    }
    s.check().unwrap();
    (s, holder, tree)
}

/// Whether the whole of a range of memory can be handed out again.
fn whole(s: &mut S, memory: u16, into: [u16; 2]) -> bool {
    // Half of it from the start, and half of the rest: only memory
    // with nothing handed out gives both (a header each is in the way
    // of two halves).
    let [a, b] = into.map(root);
    s.retype(root(memory), Kind::Untyped, 15, &[a]) == Ok(())
        && s.retype(root(memory), Kind::Untyped, 14, &[b]) == Ok(())
}

fn rounds(s: &mut S, mut step: impl FnMut(&mut S) -> Result<Progress, Error>) -> usize {
    for n in 1..2_000 {
        let r = step(s).unwrap();
        s.check().unwrap();
        if r == Progress::Done {
            return n;
        }
    }
    panic!("never done");
}

/// Taking the lent memory back costs the same whatever the cell hung
/// below it from other memory: the foreign tree is set aside whole.
#[test]
fn a_revoke_does_not_pay_for_trees_made_from_other_memory() {
    let cost = |nested: usize| {
        let (mut s, holder, tree) = world(nested);
        let n = rounds(&mut s, |s| s.revoke(root(LENT), 1));
        assert_eq!(s.object_kind(holder), None);
        // The lent memory is whole again.
        assert!(whole(&mut s, LENT, [FREE[1], FREE[2]]));
        (n, s, tree)
    };
    let (alone, ..) = cost(0);
    let (one, ..) = cost(1);
    let (three, mut s, tree) = cost(3);
    // Two steps for the one capability, however much is behind it.
    assert!(one <= alone + 2, "{alone} {one}");
    assert_eq!(one, three);

    // The tree is still there, dead: nothing names it, and its
    // outermost CNode is set aside.
    assert!(s.is_set_aside(tree[0]));
    for c in &tree {
        assert_eq!(s.object_kind(*c), Some(Kind::CNode));
    }
    assert!(!s.is_quiescent());
    // Its memory cannot be handed out again meanwhile.
    assert!(!whole(&mut s.clone(), OTHER, [FREE[3], FREE[4]]));
    // Whoever takes that memory back finishes it, and pays for it: a
    // step for each slot of each CNode.
    let n = rounds(&mut s, |s| s.revoke(root(OTHER), 1));
    assert!(n > 3 * CN, "{n}");
    for c in &tree {
        assert_eq!(s.object_kind(*c), None);
    }
    assert!(s.is_quiescent());
    assert!(whole(&mut s, OTHER, [FREE[3], FREE[4]]));
}

/// The same for a delete: whoever deletes a CNode empties what was made
/// from the CNode's own memory and sets the rest aside.
#[test]
fn a_delete_takes_in_only_what_was_made_from_the_same_memory() {
    let (mut s, holder, tree) = world(2);
    // A CNode from the holder's own memory, in the holder.
    s.retype(root(LENT), Kind::CNode, 0, &[root(FREE[0])])
        .unwrap();
    let own = obj(&s, root(FREE[0]));
    s.move_cap(root(FREE[0]), slot(holder, 3)).unwrap();
    let n = rounds(&mut s, |s| s.delete(root(HOLDER), 1));
    assert!(n > 2 * CN && n <= 2 * CN + 8, "{n}");
    assert_eq!(s.object_kind(holder), None);
    assert_eq!(s.object_kind(own), None);
    assert!(s.is_set_aside(tree[0]));
    assert_eq!(s.object_kind(tree[1]), Some(Kind::CNode));
    rounds(&mut s, |s| s.revoke(root(OTHER), 1));
    assert!(s.is_quiescent());
}

/// A destruction that someone began and left is set aside too, not
/// taken over, when it is met by the destruction of a CNode from other
/// memory.
#[test]
fn an_unfinished_destruction_from_other_memory_is_set_aside_as_it_is() {
    let (mut s, holder, tree) = world(2);
    // Begin on the foreign tree and stop.
    assert_eq!(s.delete(slot(holder, 2), 3), Ok(Progress::Preempted));
    s.check().unwrap();
    assert!(!s.is_set_aside(tree[0]));
    let n = rounds(&mut s, |s| s.revoke(root(LENT), 1));
    assert!(n <= CN + 6, "{n}");
    assert!(s.is_set_aside(tree[0]));
    rounds(&mut s, |s| s.revoke(root(OTHER), 1));
    assert!(s.is_quiescent());
}

/// The older gap this closes: a destruction rooted in other memory,
/// begun and left, used to take a CNode of the lent memory in as a
/// member, where no revoke of the lent memory could find it.
#[test]
fn memory_is_whole_again_after_its_revoke_whoever_left_a_destruction() {
    let mut s = S::boot(24).unwrap();
    s.retype(BOOT, Kind::Untyped, 16, &[root(LENT), root(OTHER)])
        .unwrap();
    // A CNode from the other memory holds the last capability to a
    // CNode from the lent memory, which has something in it.
    s.retype(root(OTHER), Kind::CNode, 0, &[root(HOLDER)])
        .unwrap();
    s.retype(root(LENT), Kind::CNode, 0, &[root(FREE[0])])
        .unwrap();
    let theirs = obj(&s, root(HOLDER));
    let ours = obj(&s, root(FREE[0]));
    s.copy(root(LENT), slot(ours, 1), Rights::READ).unwrap();
    s.move_cap(root(FREE[0]), slot(theirs, 0)).unwrap();
    // Its holder begins to delete it and stops, at every point.
    for budget in 0..(2 * CN) {
        let mut x = s.clone();
        let budget = u32::try_from(budget).unwrap();
        let left = x.delete(root(HOLDER), budget).unwrap();
        x.check().unwrap();
        rounds(&mut x, |x| x.revoke(root(LENT), 1));
        assert_eq!(x.object_kind(ours), None, "budget {budget}");
        assert!(whole(&mut x, LENT, [FREE[1], FREE[2]]), "budget {budget}");
        if left == Progress::Preempted {
            assert_eq!(x.object_kind(theirs), Some(Kind::CNode));
        }
    }
}

/// An untyped capability with the owner's right in a dying CNode takes
/// back what was made through it only for memory within the CNode's
/// own. For other memory it is dropped like a copy: what was made
/// through it passes to the capability it came from.
#[test]
fn what_was_made_through_a_foreign_untyped_capability_is_not_taken_back() {
    let (mut s, holder, _) = world(0);
    s.copy_owner(root(OTHER), slot(holder, 2), Rights::ALL)
        .unwrap();
    s.retype(slot(holder, 2), Kind::Endpoint, 0, &[root(FREE[0])])
        .unwrap();
    let made = obj(&s, root(FREE[0]));
    let n = rounds(&mut s, |s| s.revoke(root(LENT), 1));
    assert!(n <= CN + 6, "{n}");
    // Alive and usable, and below the capability the copy came from.
    assert_eq!(s.object_kind(made), Some(Kind::Endpoint));
    assert!(s.cap(root(FREE[0])).unwrap().is_some());
    assert!(s.is_quiescent());
    rounds(&mut s, |s| s.revoke(root(OTHER), 1));
    assert_eq!(s.object_kind(made), None);

    // Memory within the CNode's own is taken back as before: here the
    // very untyped object the CNode was made from.
    let (mut s, holder, _) = world(0);
    s.copy_owner(root(LENT), slot(holder, 2), Rights::ALL)
        .unwrap();
    s.retype(slot(holder, 2), Kind::Endpoint, 0, &[root(FREE[0])])
        .unwrap();
    let made = obj(&s, root(FREE[0]));
    rounds(&mut s, |s| s.delete(root(HOLDER), 1));
    assert_eq!(s.object_kind(made), None);
    assert_eq!(s.object_kind(holder), None);
    assert!(s.is_quiescent());
}

/// The same when the capability in the dying CNode is the only one
/// to its untyped object: the objects made through it pass to the
/// capability the untyped object itself was made through, the untyped
/// object stays for as long as they do, with no capability, and goes
/// with the last of them. (Found by the lockstep run: the invariant
/// checker used to call this state a bad derivation.)
#[test]
fn the_last_capability_to_foreign_memory_leaves_its_objects_to_the_memory_above() {
    let (mut s, holder, _) = world(0);
    // A piece of the other memory, its one capability in the lent CNode.
    s.retype(root(OTHER), Kind::Untyped, 12, &[root(FREE[0])])
        .unwrap();
    let piece = obj(&s, root(FREE[0]));
    s.move_cap(root(FREE[0]), slot(holder, 2)).unwrap();
    s.retype(
        slot(holder, 2),
        Kind::Endpoint,
        0,
        &[root(FREE[1]), root(FREE[2])],
    )
    .unwrap();
    let made = obj(&s, root(FREE[1]));
    rounds(&mut s, |s| s.delete(root(HOLDER), 1));
    assert_eq!(s.object_kind(holder), None);
    // The piece has no capability and is still there, under its objects.
    assert_eq!(s.caps_to(piece), 0);
    assert_eq!(s.object_kind(piece), Some(Kind::Untyped));
    assert_eq!(s.object_kind(made), Some(Kind::Endpoint));
    assert!(s.cap(root(FREE[1])).unwrap().is_some());
    assert!(s.is_quiescent());
    // Its objects are below the other memory's capability now, used
    // and copied as before.
    s.copy(root(FREE[1]), root(FREE[3]), Rights::READ).unwrap();
    s.check().unwrap();
    // Deleting them one by one lets the piece go with the last.
    s.delete(root(FREE[3]), BIG).unwrap();
    s.delete(root(FREE[1]), BIG).unwrap();
    assert_eq!(s.object_kind(piece), Some(Kind::Untyped));
    s.check().unwrap();
    s.delete(root(FREE[2]), BIG).unwrap();
    assert_eq!(s.object_kind(piece), None);
    s.check().unwrap();
    assert!(whole(&mut s, OTHER, [FREE[4], FREE[5]]));

    // And a revoke of the other memory finds them all the same.
    let (mut s, holder, _) = world(0);
    s.retype(root(OTHER), Kind::Untyped, 12, &[root(FREE[0])])
        .unwrap();
    let piece = obj(&s, root(FREE[0]));
    s.move_cap(root(FREE[0]), slot(holder, 2)).unwrap();
    s.retype(slot(holder, 2), Kind::Endpoint, 0, &[root(FREE[1])])
        .unwrap();
    rounds(&mut s, |s| s.delete(root(HOLDER), 1));
    rounds(&mut s, |s| s.revoke(root(OTHER), 1));
    assert_eq!(s.object_kind(piece), None);
    assert!(s.cap(root(FREE[1])).unwrap().is_none());
    assert!(whole(&mut s, OTHER, [FREE[4], FREE[5]]));
}

/// Nothing reaches a park slot: the largest index is no slot of any
/// CNode, for any operation.
#[test]
fn no_address_reaches_a_park_slot() {
    let (mut s, _, tree) = world(1);
    rounds(&mut s, |s| s.revoke(root(LENT), 1));
    assert!(s.is_set_aside(tree[0]));
    let park = slot(tree[0], u16::MAX);
    assert_eq!(s.cap(park), Err(Error::InvalidSlot));
    assert_eq!(s.delete(park, BIG), Err(Error::InvalidSlot));
    assert_eq!(s.revoke(park, BIG), Err(Error::InvalidSlot));
    assert_eq!(s.move_cap(park, root(FREE[3])), Err(Error::InvalidSlot));
    assert_eq!(
        s.copy(park, root(FREE[3]), Rights::READ),
        Err(Error::InvalidSlot)
    );
    assert_eq!(s.is_zombie(park), Err(Error::InvalidSlot));
}
