//! Zeroing in bounded steps (kernel spec §3.4a): one `Retype` zeroes at
//! most one step, what it zeroed is the untyped object's and stays, and
//! nothing is born before all of it is zero.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

use columen_model::{Error, Kind, ObjId, Progress, SlotRef, State, ZERO_STEP};

type S = State<24, 16>;
const STEP: u64 = 4096;
const BIG: u32 = 1_000_000;

fn root(index: u16) -> SlotRef {
    SlotRef {
        cnode: S::ROOT_CNODE,
        index,
    }
}
const U: SlotRef = S::BOOT_UNTYPED_SLOT;

fn world() -> S {
    let s = S::boot(24).unwrap().with_zero_step(STEP).unwrap();
    s.check().unwrap();
    s
}
fn obj(s: &S, at: SlotRef) -> ObjId {
    s.cap(at).unwrap().unwrap().obj
}
/// (watermark, clean) of the untyped object the capability in `at` names.
fn marks(s: &S, at: SlotRef) -> (u64, u64) {
    let v = s.obj_view(obj(s, at)).unwrap();
    (v.watermark, v.clean)
}
/// The call made until it is done: how often it answered `Preempted`.
#[track_caller]
fn repeat(s: &mut S, u: SlotRef, kind: Kind, bits: u8, dst: SlotRef) -> u64 {
    let mut n = 0;
    loop {
        let (mark, clean) = marks(s, u);
        match s.retype_step(u, kind, bits, &[dst]).unwrap() {
            Progress::Done => return n,
            Progress::Preempted => {
                n += 1;
                // A whole step more is zero, and nothing else is new.
                assert_eq!(marks(s, u), (mark, clean + STEP));
                assert_eq!(s.cap(dst), Ok(None));
                s.check().unwrap();
            }
        }
    }
}

#[test]
fn the_default_step_is_what_the_kernel_spec_says() {
    assert_eq!(ZERO_STEP, 64 * 1024);
    assert_eq!(
        S::boot(24).unwrap().with_zero_step(0).err(),
        Some(Error::BadArgument)
    );
}

#[test]
fn a_large_frame_is_zeroed_a_step_a_call_and_born_only_when_all_of_it_is() {
    let mut s = world();
    assert_eq!(marks(&s, U), (0, 0));
    // 64 KiB in steps of 4 KiB: fifteen answers to repeat, then done.
    assert_eq!(repeat(&mut s, U, Kind::Frame, 16, root(2)), 15);
    assert_eq!(marks(&s, U), (1 << 16, 1 << 16));
    assert!(s.cap(root(2)).unwrap().is_some());
    s.check().unwrap();
    // A small object costs one call, as it did.
    assert_eq!(repeat(&mut s, U, Kind::Frame, 0, root(3)), 0);
    assert_eq!(marks(&s, U), ((1 << 16) + 4096, (1 << 16) + 4096));
}

#[test]
fn the_gap_before_an_aligned_object_is_zeroed_too_and_nothing_is_thrown_away() {
    let mut s = world();
    assert_eq!(repeat(&mut s, U, Kind::Frame, 0, root(2)), 0);
    // The next 64 KiB frame starts at 64 KiB: 60 KiB of gap and 64 KiB
    // of frame, 31 steps, the last of which also makes the frame.
    assert_eq!(repeat(&mut s, U, Kind::Frame, 16, root(3)), 30);
    assert_eq!(marks(&s, U), (2 << 16, 2 << 16));

    // Another size in the middle of someone's zeroing: clean never
    // falls, and the smaller object takes what is already clean.
    for _ in 0..5 {
        assert_eq!(
            s.retype_step(U, Kind::Frame, 16, &[root(4)]),
            Ok(Progress::Preempted)
        );
    }
    let (mark, clean) = marks(&s, U);
    assert_eq!(clean, mark + 5 * STEP);
    assert_eq!(repeat(&mut s, U, Kind::Frame, 13, root(5)), 0);
    assert_eq!(marks(&s, U), (mark + 8192, clean));
    // The first caller goes on from where the object is, not from the
    // start: its frame now starts 64 KiB further up, past a new gap,
    // and the three steps still clean are not zeroed again (27 steps
    // for the 108 KiB between clean and the frame's end).
    assert_eq!(repeat(&mut s, U, Kind::Frame, 16, root(4)), 26);
    s.check().unwrap();
}

#[test]
fn every_refusal_comes_before_any_zeroing() {
    let mut s = world();
    assert_eq!(repeat(&mut s, U, Kind::Frame, 0, root(2)), 0);
    let before = marks(&s, U);
    // An occupied destination, too many, a size that is none, no room.
    assert_eq!(
        s.retype_step(U, Kind::Frame, 16, &[root(2)]),
        Err(Error::OccupiedSlot)
    );
    assert_eq!(
        s.retype_step(U, Kind::Frame, 16, &[]),
        Err(Error::BadArgument)
    );
    assert_eq!(
        s.retype_step(U, Kind::Frame, 22, &[root(3)]),
        Err(Error::BadArgument)
    );
    assert_eq!(
        s.retype_step(U, Kind::Untyped, 24, &[root(3)]),
        Err(Error::BadArgument)
    );
    assert_eq!(marks(&s, U), before);
    s.check().unwrap();
}

#[test]
fn memory_that_comes_back_is_not_clean() {
    let mut s = world();
    assert_eq!(repeat(&mut s, U, Kind::Frame, 16, root(2)), 15);
    // Some more zeroed beyond the frame, for an object never made.
    assert_eq!(
        s.retype_step(U, Kind::Frame, 16, &[root(3)]),
        Ok(Progress::Preempted)
    );
    assert_eq!(marks(&s, U), (1 << 16, (1 << 16) + STEP));
    // The last child goes: the watermark and clean return together.
    assert_eq!(s.delete(root(2), BIG), Ok(Progress::Done));
    assert_eq!(marks(&s, U), (0, 0));
    s.check().unwrap();
    // And the frame made there again is zeroed again, all of it.
    assert_eq!(repeat(&mut s, U, Kind::Frame, 16, root(2)), 15);
}

#[test]
fn a_smaller_untyped_object_starts_with_nothing_clean_and_its_reset_is_its_own() {
    let mut s = world();
    // Memory that held an object, back in the untyped object.
    assert_eq!(repeat(&mut s, U, Kind::Frame, 16, root(2)), 15);
    assert_eq!(s.delete(root(2), BIG), Ok(Progress::Done));
    // The same memory as a smaller untyped object: not zeroed, so not
    // clean, whatever its size (review finding C-Z-1).
    assert_eq!(repeat(&mut s, U, Kind::Untyped, 17, root(3)), 0);
    assert_eq!(marks(&s, root(3)), (0, 0));
    assert_eq!(marks(&s, U), (1 << 17, 1 << 17));
    // A frame from it is zeroed in full.
    assert_eq!(repeat(&mut s, root(3), Kind::Frame, 16, root(4)), 15);
    assert_eq!(marks(&s, root(3)), (1 << 16, 1 << 16));

    // The parent zeroes ahead; the child's last object goes. Only the
    // child's numbers return.
    assert_eq!(
        s.retype_step(U, Kind::Frame, 16, &[root(5)]),
        Ok(Progress::Preempted)
    );
    let parent = marks(&s, U);
    assert_eq!(parent, (1 << 17, (1 << 17) + STEP));
    assert_eq!(s.delete(root(4), BIG), Ok(Progress::Done));
    assert_eq!(marks(&s, root(3)), (0, 0));
    assert_eq!(marks(&s, U), parent);
    s.check().unwrap();
}

#[test]
fn a_parents_clean_memory_under_a_new_untyped_object_is_only_passed_over() {
    let mut s = world();
    for _ in 0..3 {
        assert_eq!(
            s.retype_step(U, Kind::Frame, 16, &[root(2)]),
            Ok(Progress::Preempted)
        );
    }
    assert_eq!(marks(&s, U), (0, 3 * STEP));
    // Smaller than what is clean: clean stays where it is.
    assert_eq!(repeat(&mut s, U, Kind::Untyped, 13, root(3)), 0);
    assert_eq!(marks(&s, U), (8192, 3 * STEP));
    // Larger: clean is the watermark, with nothing between.
    assert_eq!(repeat(&mut s, U, Kind::Untyped, 16, root(4)), 0);
    assert_eq!(marks(&s, U), (2 << 16, 2 << 16));
    assert_eq!(marks(&s, root(3)), (0, 0));
    assert_eq!(marks(&s, root(4)), (0, 0));
    s.check().unwrap();
}

#[test]
fn device_memory_is_never_zeroed_and_never_answers_repeat() {
    let mut s = S::boot_with_device(24, 16)
        .unwrap()
        .with_zero_step(16)
        .unwrap();
    let d = S::device_untyped_slot();
    assert_eq!(marks(&s, d), (0, 0));
    assert_eq!(
        s.retype_step(d, Kind::Frame, 0, &[root(12)]),
        Ok(Progress::Done)
    );
    assert_eq!(marks(&s, d).1, 0);
    s.check().unwrap();
}

#[test]
fn a_retype_under_a_revoke_is_refused_before_it_zeroes() {
    let mut s = world();
    for i in 2..6 {
        assert_eq!(repeat(&mut s, U, Kind::Frame, 0, root(i)), 0);
    }
    let before = marks(&s, U);
    assert_eq!(s.revoke(U, 1), Ok(Progress::Preempted));
    assert_eq!(
        s.retype_step(U, Kind::Frame, 16, &[root(8)]),
        Err(Error::RevokeInProgress)
    );
    assert_eq!(marks(&s, U).1, before.1);
    assert_eq!(s.revoke(U, BIG), Ok(Progress::Done));
    assert_eq!(marks(&s, U), (0, 0));
    s.check().unwrap();
}

/// Headers are taken from the far end, and a call that makes many small
/// objects takes many. Memory zeroed ahead for a larger object can reach
/// up to where they go: what the headers then take is no longer clean.
#[test]
fn clean_memory_gives_way_to_the_headers_of_what_is_made_below_it() {
    let mut s = S::boot(24).unwrap().with_zero_step(64).unwrap();
    // A small untyped object of its own, 16 KiB.
    assert_eq!(s.retype(U, Kind::Untyped, 14, &[root(2)]), Ok(()));
    let small = root(2);
    let headers = |s: &S| s.obj_view(obj(s, small)).unwrap().headers;
    // Three endpoints that stay, and small objects made and deleted
    // until the headers they leave behind fill a quarter of it and the
    // watermark is past the first page.
    let stay: Vec<SlotRef> = [3, 14, 15].map(root).to_vec();
    assert_eq!(s.retype(small, Kind::Endpoint, 0, &stay), Ok(()));
    while headers(&s) < 3712 {
        assert_eq!(s.retype(small, Kind::Reply, 0, &[root(4)]), Ok(()));
        assert_eq!(s.delete(root(4), BIG), Ok(Progress::Done));
    }
    let taken = headers(&s);
    assert!(taken <= 4032, "{taken}");
    assert!(marks(&s, small).0 > 4096 && marks(&s, small).0 <= 8192);
    // A frame that just fits at 8,192 to 12,288, zeroed up to its last
    // step and not made.
    while marks(&s, small).1 < 12288 - 64 {
        assert_eq!(
            s.retype_step(small, Kind::Frame, 0, &[root(5)]),
            Ok(Progress::Preempted)
        );
    }
    let (mark, clean) = marks(&s, small);
    assert_eq!(clean, 12224);
    // Eight small objects below it: their headers reach down into what was
    // clean, and clean gives way to exactly where they begin.
    let dsts: Vec<SlotRef> = (6..14).map(root).collect();
    assert_eq!(
        s.retype_step(small, Kind::Reply, 0, &dsts),
        Ok(Progress::Done)
    );
    s.check().unwrap();
    let after = marks(&s, small);
    assert!(after.0 > mark);
    assert_eq!(headers(&s), taken + 8 * 64);
    assert!(clean + headers(&s) > 1 << 14);
    assert_eq!(after.1, (1 << 14) - headers(&s));
    // The frame no longer fits, and is refused before any zeroing.
    assert_eq!(
        s.retype_step(small, Kind::Frame, 0, &[root(5)]),
        Err(Error::NoMemory)
    );
    assert_eq!(marks(&s, small), after);
}
