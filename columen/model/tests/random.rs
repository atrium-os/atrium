//! Random operation sequences against the model, checking every invariant
//! after every call. This is the seed of the lockstep fuzzer that will later
//! drive the kernel and the model with the same inputs.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::panic
)]

use columen_model::{Error, Kind, ObjId, Progress, Rights, SlotRef, State};

const OBJS: usize = 24;
const CN: usize = 6;
type S = State<OBJS, CN>;
const BIG: u32 = 1_000_000;

/// xorshift64*: small, deterministic, and good enough to explore.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as u64) as usize]
    }
}

fn all_slots() -> impl Iterator<Item = SlotRef> {
    (0..OBJS as u16).flat_map(|o| {
        (0..CN as u16).map(move |i| SlotRef {
            cnode: ObjId(o),
            index: i,
        })
    })
}

/// A slot reference: usually inside a live CNode, sometimes anywhere.
fn any_slot(s: &S, rng: &mut Rng) -> SlotRef {
    let cnodes: Vec<u16> = (0..OBJS as u16)
        .filter(|o| s.object_kind(ObjId(*o)) == Some(Kind::CNode))
        .collect();
    let cnode = if cnodes.is_empty() || rng.below(20) == 0 {
        rng.below(OBJS as u64 + 1) as u16
    } else {
        rng.pick(&cnodes)
    };
    SlotRef {
        cnode: ObjId(cnode),
        index: rng.below(CN as u64 + 1) as u16,
    }
}

/// A slot that holds a capability, if there is one.
fn full_slot(s: &S, rng: &mut Rng) -> Option<SlotRef> {
    let full: Vec<SlotRef> = all_slots()
        .filter(|r| matches!(s.cap(*r), Ok(Some(_))))
        .collect();
    (!full.is_empty()).then(|| rng.pick(&full))
}

fn source(s: &S, rng: &mut Rng) -> SlotRef {
    if rng.below(8) == 0 {
        any_slot(s, rng)
    } else {
        full_slot(s, rng).unwrap_or(S::BOOT_UNTYPED_SLOT)
    }
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Retype(SlotRef, Kind, u8, [SlotRef; 3], usize),
    Copy(SlotRef, SlotRef, Rights),
    Mint(SlotRef, SlotRef, Rights, u64),
    Move(SlotRef, SlotRef),
    Delete(SlotRef),
    Revoke(SlotRef),
}

fn random_op(s: &S, rng: &mut Rng) -> Op {
    let rights = Rights::from_bits(rng.below(8) as u8);
    match rng.below(100) {
        0..=34 => {
            let untyped: Vec<SlotRef> = all_slots()
                .filter(|r| matches!(s.cap(*r), Ok(Some(c)) if c.kind == Kind::Untyped))
                .collect();
            let from = if untyped.is_empty() || rng.below(10) == 0 {
                source(s, rng)
            } else {
                rng.pick(&untyped)
            };
            let kind = rng.pick(&[
                Kind::Untyped,
                Kind::CNode,
                Kind::CNode,
                Kind::Endpoint,
                Kind::Notification,
                Kind::Frame,
            ]);
            let bits = if kind == Kind::Untyped {
                6 + rng.below(12) as u8
            } else {
                0
            };
            let dsts = [any_slot(s, rng), any_slot(s, rng), any_slot(s, rng)];
            Op::Retype(from, kind, bits, dsts, 1 + rng.below(3) as usize)
        }
        35..=59 => Op::Copy(source(s, rng), any_slot(s, rng), rights),
        60..=69 => {
            // Mostly aim at capabilities that can be badged, or mint would
            // almost always be refused and never really be exercised.
            let badgeable: Vec<SlotRef> = all_slots()
                .filter(|r| matches!(s.cap(*r), Ok(Some(c)) if c.kind.badgeable() && c.badge == 0))
                .collect();
            let from = if badgeable.is_empty() || rng.below(4) == 0 {
                source(s, rng)
            } else {
                rng.pick(&badgeable)
            };
            let badge = if rng.below(10) == 0 {
                0
            } else {
                1 + rng.below(5)
            };
            Op::Mint(from, any_slot(s, rng), rights, badge)
        }
        70..=79 => Op::Move(source(s, rng), any_slot(s, rng)),
        80..=91 => Op::Delete(source(s, rng)),
        _ => Op::Revoke(source(s, rng)),
    }
}

fn apply(s: &mut S, op: Op, budget: u32) -> Result<Progress, Error> {
    match op {
        Op::Retype(u, kind, bits, dsts, n) => s.retype(u, kind, bits, &dsts[..n], budget),
        Op::Copy(a, b, r) => s.copy(a, b, r, budget),
        Op::Mint(a, b, r, badge) => s.mint(a, b, r, badge, budget),
        Op::Move(a, b) => s.move_cap(a, b, budget),
        Op::Delete(a) => s.delete(a, budget),
        Op::Revoke(a) => s.revoke(a, budget),
    }
}

fn label(op: Op) -> usize {
    match op {
        Op::Retype(..) => 0,
        Op::Copy(..) => 1,
        Op::Mint(..) => 2,
        Op::Move(..) => 3,
        Op::Delete(..) => 4,
        Op::Revoke(..) => 5,
    }
}

fn steps_per_seed() -> u64 {
    std::env::var("COLUMEN_FUZZ_STEPS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(6_000)
}

/// Any sequence of operations, with any budgets and any interleaving of
/// preempted operations, keeps every invariant, never reports an internal
/// error, and can always be driven to completion.
#[test]
fn random_sequences_keep_every_invariant() {
    let mut done = [0u64; 6];
    let mut preempted = 0u64;
    let mut reboots = 0u64;
    for seed in 1..=8u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut s = S::boot(20).unwrap();
        for step in 0..steps_per_seed() {
            // If the root CNode has been destroyed nothing is reachable.
            if s.object_kind(S::ROOT_CNODE) != Some(Kind::CNode) && s.is_quiescent() {
                let live = (0..OBJS as u16)
                    .filter(|o| s.object_kind(ObjId(*o)).is_some())
                    .count();
                if live == 0 || rng.below(50) == 0 {
                    s = S::boot(20).unwrap();
                    reboots += 1;
                }
            }
            let op = random_op(&s, &mut rng);
            let budget = rng.pick(&[0, 1, 1, 2, 3, 7, BIG, BIG]);
            let r = apply(&mut s, op, budget);
            if let Err(v) = s.check() {
                panic!("seed {seed} step {step}: {v:?} after {op:?} (budget {budget}) -> {r:?}");
            }
            match r {
                Err(Error::Internal) => panic!("seed {seed} step {step}: internal error on {op:?}"),
                Ok(Progress::Done) => {
                    assert!(
                        s.is_quiescent(),
                        "seed {seed} step {step}: done but not settled"
                    );
                    done[label(op)] += 1;
                }
                Ok(Progress::Preempted) => {
                    preempted += 1;
                    // Half the time, drive the same operation to its end one
                    // step at a time; otherwise let other operations cut in.
                    if rng.below(2) == 0 {
                        let mut finished = false;
                        for _ in 0..100_000 {
                            let again = apply(&mut s, op, 1);
                            s.check().unwrap();
                            assert_ne!(again, Err(Error::Internal));
                            if again != Ok(Progress::Preempted) {
                                finished = true;
                                break;
                            }
                        }
                        assert!(finished, "seed {seed} step {step}: {op:?} never finished");
                    }
                }
                Err(_) => {}
            }
        }
    }
    // The run means nothing unless every operation actually happened.
    for (i, n) in done.iter().enumerate() {
        assert!(*n > 200, "operation {i} completed only {n} times: {done:?}");
    }
    assert!(preempted > 200, "only {preempted} preemptions");
    assert!(reboots > 0, "the root CNode was never destroyed");
}

/// Revoke is complete: when it reports `Done`, every slot that was a
/// descendant when it began is empty, and the revoked capability has no
/// children.
#[test]
fn revoke_empties_every_descendant() {
    let mut revokes_with_descendants = 0u64;
    for seed in 100..=107u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut s = S::boot(20).unwrap();
        for step in 0..steps_per_seed() / 2 {
            if s.object_kind(S::ROOT_CNODE) != Some(Kind::CNode) {
                s = S::boot(20).unwrap();
            }
            // Build with everything but revoke, never preempted.
            let op = random_op(&s, &mut rng);
            if !matches!(op, Op::Revoke(_)) {
                let _ = apply(&mut s, op, BIG);
            }
            if rng.below(12) != 0 {
                continue;
            }
            let Some(target) = full_slot(&s, &mut rng) else {
                continue;
            };
            let below: Vec<SlotRef> = all_slots()
                .filter(|r| matches!(s.cap(*r), Ok(Some(_))))
                .filter(|r| s.is_descendant(*r, target).unwrap())
                .collect();
            let budget = rng.pick(&[1, 2, 5, BIG]);
            let mut last = s.revoke(target, budget);
            for _ in 0..100_000 {
                if last != Ok(Progress::Preempted) {
                    break;
                }
                s.check().unwrap();
                last = s.revoke(target, budget);
            }
            s.check().unwrap();
            assert!(
                matches!(last, Ok(Progress::Done) | Err(Error::InvalidSlot)),
                "seed {seed} step {step}: {last:?}"
            );
            assert!(s.is_quiescent());
            for r in &below {
                assert!(
                    !matches!(s.cap(*r), Ok(Some(_))),
                    "seed {seed} step {step}: {r:?} survived the revoke of {target:?}"
                );
            }
            if let Ok(Some(_)) = s.cap(target) {
                assert!(!s.has_children(target).unwrap());
                assert!(!s.is_revoking(target).unwrap());
            }
            if !below.is_empty() {
                revokes_with_descendants += 1;
            }
        }
    }
    assert!(
        revokes_with_descendants > 100,
        "only {revokes_with_descendants} real revokes"
    );
}
