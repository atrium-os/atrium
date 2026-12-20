//! Random operation sequences against the model, checking every invariant
//! after every call. This is the seed of the lockstep fuzzer that will later
//! drive the kernel and the model with the same inputs.
//!
//! The model's own invariant check reads the same links the operations
//! write. So these tests also keep a record of their own, the [`Ghost`]:
//! for each capability, which capabilities it was derived from, written
//! down from the results of the operations alone. What the model says
//! about parents, and what a revoke leaves behind, is compared with that.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::panic
)]

use std::collections::{HashMap, HashSet};

use columen_model::{Access, Error, Kind, ObjId, Progress, Rights, SlotRef, State};

const OBJS: usize = 24;
const CN: usize = 8;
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

fn all_objects() -> impl Iterator<Item = ObjId> {
    (0..OBJS as u16).map(ObjId)
}

fn usable(s: &S, r: SlotRef) -> bool {
    matches!(s.cap(r), Ok(Some(_)))
}

/// A slot reference: usually inside a CNode, sometimes anywhere.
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

/// A slot that holds a usable capability, if there is one.
fn full_slot(s: &S, rng: &mut Rng) -> Option<SlotRef> {
    let full: Vec<SlotRef> = all_slots().filter(|r| usable(s, *r)).collect();
    (!full.is_empty()).then(|| rng.pick(&full))
}

fn source(s: &S, rng: &mut Rng) -> SlotRef {
    match rng.below(16) {
        0 | 1 => any_slot(s, rng),
        // Aim at unfinished destructions too, as their deleter would.
        2 => {
            let zombies: Vec<SlotRef> = all_slots()
                .filter(|r| s.is_zombie(*r) == Ok(true))
                .collect();
            if zombies.is_empty() {
                any_slot(s, rng)
            } else {
                rng.pick(&zombies)
            }
        }
        _ => full_slot(s, rng).unwrap_or(S::BOOT_UNTYPED_SLOT),
    }
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Retype(SlotRef, Kind, u8, [SlotRef; 3], usize),
    Copy(SlotRef, SlotRef, Rights),
    /// A copy that may keep the owner's right.
    CopyOwner(SlotRef, SlotRef, Rights),
    Map(SlotRef, SlotRef, Access, Option<SlotRef>),
    Unmap(SlotRef),
    Seal(SlotRef),
    Bind(SlotRef, SlotRef, SlotRef),
    MakeDomain(SlotRef, SlotRef, SlotRef),
    Endorse(SlotRef, SlotRef, SlotRef),
    /// Not a kernel call: a thread or device writes through a mapping.
    Store(SlotRef),
    Mint(SlotRef, SlotRef, Rights, u64),
    Move(SlotRef, SlotRef),
    Delete(SlotRef),
    Revoke(SlotRef),
    /// The kernel gives up a revoke whose thread was stopped.
    Abort(SlotRef),
    MapTable(SlotRef, SlotRef),
    UnmapTable(SlotRef),
}

/// A slot holding a usable capability of one of `kinds`; failing that, or
/// now and then, any source at all.
fn of_kind(s: &S, rng: &mut Rng, kinds: &[Kind]) -> SlotRef {
    let found: Vec<SlotRef> = all_slots()
        .filter(|r| matches!(s.cap(*r), Ok(Some(c)) if kinds.contains(&c.kind)))
        .collect();
    if found.is_empty() || rng.below(12) == 0 {
        source(s, rng)
    } else {
        rng.pick(&found)
    }
}

fn frame_op(s: &S, rng: &mut Rng) -> Op {
    let frame = of_kind(s, rng, &[Kind::Frame]);
    match rng.below(24) {
        // Mostly as an owner would: a table that is out, into a space
        // that has none.
        20..=22 => {
            let slot_where = |want: &dyn Fn(&S, ObjId, Kind) -> bool| {
                let found: Vec<SlotRef> = all_slots()
                    .filter(|r| matches!(s.cap(*r), Ok(Some(c)) if want(s, c.obj, c.kind)))
                    .collect();
                found
            };
            let bare = slot_where(&|s, obj, kind| {
                matches!(kind, Kind::AddressSpace | Kind::DmaDomain) && s.table_of(obj).is_none()
            });
            let space = if bare.is_empty() || rng.below(6) == 0 {
                of_kind(s, rng, &[Kind::AddressSpace, Kind::DmaDomain])
            } else {
                rng.pick(&bare)
            };
            Op::MapTable(of_kind(s, rng, &[Kind::PageTable]), space)
        }
        23 => Op::UnmapTable(of_kind(s, rng, &[Kind::PageTable])),
        0..=8 => {
            let space = of_kind(s, rng, &[Kind::AddressSpace, Kind::DmaDomain]);
            let access = rng.pick(&[Access::Read, Access::Write, Access::Write, Access::Exec]);
            let grant = if access == Access::Exec || rng.below(8) == 0 {
                (rng.below(8) != 0).then(|| of_kind(s, rng, &[Kind::ExecGrant]))
            } else {
                None
            };
            // Some executable attempts go the way signed code is loaded:
            // a ticket, and a capability to the frame it is for.
            if access == Access::Exec && rng.below(3) == 0 {
                let signed: Vec<(SlotRef, SlotRef)> = all_slots()
                    .filter_map(|g| {
                        let (obj, _) = s.cap(g).ok()??.ticket?;
                        let f = all_slots().find(|r| {
                            matches!(s.cap(*r), Ok(Some(c)) if c.obj == obj)
                                && s.mapping(*r) == Ok(None)
                        })?;
                        Some((f, g))
                    })
                    .collect();
                if !signed.is_empty() {
                    let (f, g) = rng.pick(&signed);
                    return Op::Map(f, space, access, Some(g));
                }
            }
            // Half of the rest go the way a JIT's would: a bound grant, and
            // the address space it is bound to.
            if access == Access::Exec && rng.below(2) == 0 {
                let jit: Vec<(SlotRef, SlotRef)> = all_slots()
                    .filter_map(|g| {
                        let (space, _) = s.cap(g).ok()??.bound?;
                        let sp = all_slots()
                            .find(|r| matches!(s.cap(*r), Ok(Some(c)) if c.obj == space))?;
                        Some((g, sp))
                    })
                    .collect();
                if !jit.is_empty() {
                    let (g, sp) = rng.pick(&jit);
                    return Op::Map(frame, sp, access, Some(g));
                }
            }
            Op::Map(frame, space, access, grant)
        }
        9..=10 => {
            let mapped: Vec<SlotRef> = all_slots()
                .filter(|r| matches!(s.mapping(*r), Ok(Some(_))))
                .collect();
            if mapped.is_empty() || rng.below(6) == 0 {
                Op::Unmap(frame)
            } else {
                Op::Unmap(rng.pick(&mapped))
            }
        }
        11 => Op::Seal(frame),
        12..=13 => Op::Bind(
            of_kind(s, rng, &[Kind::ExecGrant]),
            of_kind(s, rng, &[Kind::AddressSpace]),
            empty_slot(s, rng),
        ),
        15..=16 => {
            // Mostly as the verifier would: a sealed frame, an unbound grant.
            let sealed: Vec<SlotRef> = all_slots()
                .filter(|r| matches!(s.cap(*r), Ok(Some(c)) if s.is_sealed(c.obj)))
                .collect();
            let f = if sealed.is_empty() || rng.below(5) == 0 {
                frame
            } else {
                rng.pick(&sealed)
            };
            let unbound: Vec<SlotRef> = all_slots()
                .filter(|r| {
                    matches!(s.cap(*r), Ok(Some(c))
                    if c.kind == Kind::ExecGrant && c.bound.is_none() && c.ticket.is_none())
                })
                .collect();
            let g = if unbound.is_empty() || rng.below(5) == 0 {
                of_kind(s, rng, &[Kind::ExecGrant])
            } else {
                rng.pick(&unbound)
            };
            Op::Endorse(f, g, empty_slot(s, rng))
        }
        14 => Op::MakeDomain(
            of_kind(s, rng, &[Kind::Untyped]),
            of_kind(s, rng, &[Kind::IommuControl]),
            empty_slot(s, rng),
        ),
        // Stores are aimed at any slot: hardware does not ask whether the
        // capability can still be named.
        _ => {
            let mapped: Vec<SlotRef> = all_slots()
                .filter(|r| matches!(s.mapping(*r), Ok(Some(_))))
                .collect();
            match rng.below(6) {
                0 => Op::Store(any_slot(s, rng)),
                1 => Op::Store(frame),
                _ if mapped.is_empty() => Op::Store(frame),
                _ => Op::Store(rng.pick(&mapped)),
            }
        }
    }
}

/// An empty slot of a CNode that can be reached; failing that, any slot.
fn empty_slot(s: &S, rng: &mut Rng) -> SlotRef {
    let empty: Vec<SlotRef> = all_slots()
        .filter(|r| s.object_kind(r.cnode) == Some(Kind::CNode) && !s.holds(*r))
        .collect();
    if empty.is_empty() {
        any_slot(s, rng)
    } else {
        rng.pick(&empty)
    }
}

/// A mix that keeps frames, address spaces and grants around for long
/// enough to meet every frame rule: the world is small and the general mix
/// deletes things almost as fast as it makes them, so this one makes what
/// is missing and aims at slots that can take it.
fn frame_heavy_op(s: &S, rng: &mut Rng) -> Op {
    let has = |k: Kind| all_slots().any(|r| matches!(s.cap(r), Ok(Some(c)) if c.kind == k));
    // This mix fills the slots. When there is hardly room left, make
    // more: another CNode, or failing that one frame capability fewer.
    let room = all_slots()
        .filter(|r| s.object_kind(r.cnode) == Some(Kind::CNode) && !s.holds(*r))
        .count();
    if room < 3 && rng.below(3) == 0 {
        if room > 0 {
            let dst = empty_slot(s, rng);
            return Op::Retype(
                of_kind(s, rng, &[Kind::Untyped]),
                Kind::CNode,
                0,
                [dst, dst, dst],
                1,
            );
        }
        if has(Kind::Frame) {
            return Op::Delete(of_kind(s, rng, &[Kind::Frame]));
        }
    }
    // Nothing is mapped without a table: give a space that has none a
    // table that is out, when there is one of each.
    if rng.below(4) == 0 {
        let find = |want: &dyn Fn(ObjId, Kind) -> bool| {
            all_slots().find(|r| matches!(s.cap(*r), Ok(Some(c)) if want(c.obj, c.kind)))
        };
        let bare = find(&|obj, kind| {
            matches!(kind, Kind::AddressSpace | Kind::DmaDomain) && s.table_of(obj).is_none()
        });
        let out = find(&|obj, kind| {
            kind == Kind::PageTable && all_objects().all(|sp| s.table_of(sp) != Some(obj))
        });
        if let (Some(space), Some(table)) = (bare, out) {
            return Op::MapTable(table, space);
        }
    }
    match rng.below(20) {
        0..=2 => {
            let mut kind = rng.pick(&[Kind::Frame, Kind::AddressSpace, Kind::PageTable]);
            for k in [Kind::PageTable, Kind::Frame, Kind::AddressSpace] {
                if !has(k) {
                    kind = k;
                }
            }
            let dst = empty_slot(s, rng);
            Op::Retype(
                of_kind(s, rng, &[Kind::Untyped]),
                kind,
                0,
                [dst, dst, dst],
                1,
            )
        }
        // More than one capability to a frame, so that what one holder
        // maps meets what another does.
        3..=4 => Op::CopyOwner(
            of_kind(s, rng, &[Kind::Frame]),
            empty_slot(s, rng),
            Rights::ALL,
        ),
        // One holder has the frame mapped; another, through its own
        // capability, asks for the access that must not go with it.
        5..=6 => {
            let rivals: Vec<(SlotRef, Access)> = all_slots()
                .filter_map(|r| {
                    let m = s.mapping(r).ok()??;
                    let obj = s.cap(r).ok()??.obj;
                    let other = all_slots().find(|o| {
                        matches!(s.cap(*o), Ok(Some(c)) if c.obj == obj)
                            && s.mapping(*o) == Ok(None)
                    })?;
                    match m.access {
                        Access::Write => Some((other, Access::Exec)),
                        Access::Exec => Some((other, Access::Write)),
                        Access::Read => None,
                    }
                })
                .collect();
            if rivals.is_empty() {
                return frame_op(s, rng);
            }
            let (other, access) = rng.pick(&rivals);
            // An executable rival needs a grant that would otherwise do:
            // a bound one, in its own address space.
            let jit = all_slots().find_map(|g| {
                let (space, _) = s.cap(g).ok()??.bound?;
                let sp =
                    all_slots().find(|r| matches!(s.cap(*r), Ok(Some(c)) if c.obj == space))?;
                Some((g, sp))
            });
            if let (Access::Exec, Some((g, sp))) = (access, jit) {
                return Op::Map(other, sp, access, Some(g));
            }
            Op::Map(
                other,
                of_kind(s, rng, &[Kind::AddressSpace, Kind::DmaDomain]),
                access,
                (access == Access::Exec).then(|| of_kind(s, rng, &[Kind::ExecGrant])),
            )
        }
        // Move one end of an executable mapping: the frame capability or
        // the ticket or grant it was mapped with (review finding C8-2).
        7 => {
            let ends: Vec<SlotRef> = all_slots()
                .filter(|r| matches!(s.mapping(*r), Ok(Some(m)) if m.access == Access::Exec))
                .flat_map(|r| {
                    let via = s.mapping(r).ok().flatten().and_then(|m| m.via);
                    [Some(r), via].into_iter().flatten()
                })
                .collect();
            if ends.is_empty() {
                return frame_op(s, rng);
            }
            Op::Move(rng.pick(&ends), empty_slot(s, rng))
        }
        8..=16 => frame_op(s, rng),
        _ => random_op(s, rng),
    }
}

fn random_op(s: &S, rng: &mut Rng) -> Op {
    if rng.below(8) == 0 {
        return frame_op(s, rng);
    }
    // Mostly keep the right to revoke, or revokes would rarely be allowed.
    let rights = if rng.below(3) == 0 {
        Rights::from_bits(rng.below(16) as u8)
    } else {
        Rights::ALL
    };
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
                Kind::Endpoint,
                Kind::Notification,
                Kind::Frame,
                Kind::Frame,
                Kind::AddressSpace,
                Kind::PageTable,
                Kind::DmaDomain,
                Kind::ExecGrant,
            ]);
            let bits = if kind == Kind::Untyped {
                6 + rng.below(12) as u8
            } else {
                0
            };
            let dsts = [any_slot(s, rng), any_slot(s, rng), any_slot(s, rng)];
            Op::Retype(from, kind, bits, dsts, 1 + rng.below(3) as usize)
        }
        35..=44 => Op::Copy(source(s, rng), any_slot(s, rng), rights),
        45..=57 => Op::CopyOwner(source(s, rng), any_slot(s, rng), rights),
        58..=73 => {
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
        74..=83 => Op::Move(source(s, rng), any_slot(s, rng)),
        84..=92 => Op::Delete(source(s, rng)),
        93..=97 => Op::Revoke(source(s, rng)),
        _ => {
            let marked: Vec<SlotRef> = all_slots()
                .filter(|r| s.is_revoking(*r) == Ok(true))
                .collect();
            if marked.is_empty() {
                Op::Abort(source(s, rng))
            } else {
                Op::Abort(rng.pick(&marked))
            }
        }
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
        Op::Abort(..) => 6,
        Op::CopyOwner(..) => 7,
        Op::Map(..) => 8,
        Op::Unmap(..) => 9,
        Op::Seal(..) => 10,
        Op::Bind(..) => 11,
        Op::Store(..) => 12,
        Op::MakeDomain(..) => 13,
        Op::Endorse(..) => 14,
        Op::MapTable(..) => 15,
        Op::UnmapTable(..) => 16,
    }
}

/// Where a capability came from, as the test saw it happen.
#[derive(Clone, Debug)]
struct Line {
    /// A number given to the capability when it was created.
    id: u64,
    /// The capabilities it was derived from, outermost first.
    ancestors: Vec<u64>,
}

/// The test's own record of every capability and its derivation.
struct Ghost {
    next: u64,
    at: HashMap<SlotRef, Line>,
    /// Capabilities with a revoke begun and not yet seen to end.
    revoking: HashSet<u64>,
    /// How many derivations the model refused because of a revoke.
    refused: u64,
    /// How many revokes in progress were given up.
    given_up: u64,
    /// The test's own record of mappings: the capability each was made
    /// through, the frame, and how it was mapped.
    maps: HashMap<SlotRef, (ObjId, Access)>,
    /// For each executable mapping, the number of the ticket or bound
    /// grant that allowed it: the mapping goes when that goes.
    via: HashMap<SlotRef, u64>,
    /// Frames the test saw sealed, with the number of stores each had
    /// received by then.
    sealed: HashMap<ObjId, u64>,
    /// ExecGrant capabilities the test saw bound, by their number, with
    /// the address space each was bound to. Copies inherit it.
    bound: HashMap<u64, ObjId>,
    /// Exec tickets and their copies, by number: the frame object each
    /// vouches for, and which of the objects that have had that number.
    tickets: HashMap<u64, (ObjId, u64)>,
    /// How many objects have been made with each object number.
    made: HashMap<ObjId, u64>,
    /// Coverage of the frame rules.
    cover: Cover,
}

#[derive(Default, Clone, Copy, Debug)]
struct Cover {
    exec_maps: u64,
    exec_unsealed: u64,
    exec_endorsed: u64,
    stores_refused: u64,
    seals_refused: u64,
    writes_refused_sealed: u64,
    conflicts: u64,
    sealed_then_checked: u64,
}
impl Cover {
    fn add(&mut self, o: Cover) {
        self.exec_maps += o.exec_maps;
        self.exec_unsealed += o.exec_unsealed;
        self.exec_endorsed += o.exec_endorsed;
        self.stores_refused += o.stores_refused;
        self.seals_refused += o.seals_refused;
        self.writes_refused_sealed += o.writes_refused_sealed;
        self.conflicts += o.conflicts;
        self.sealed_then_checked += o.sealed_then_checked;
    }
}

impl Ghost {
    fn boot() -> Ghost {
        let mut g = Ghost {
            next: 1,
            at: HashMap::new(),
            revoking: HashSet::new(),
            refused: 0,
            given_up: 0,
            maps: HashMap::new(),
            via: HashMap::new(),
            sealed: HashMap::new(),
            bound: HashMap::new(),
            tickets: HashMap::new(),
            made: HashMap::new(),
            cover: Cover::default(),
        };
        g.create(S::ROOT_CNODE_SLOT, None);
        g.create(S::BOOT_UNTYPED_SLOT, None);
        g.create(S::exec_grant_slot(), None);
        g.create(S::iommu_control_slot(), None);
        g
    }

    fn create(&mut self, at: SlotRef, from: Option<&Line>) {
        let mut ancestors = Vec::new();
        if let Some(parent) = from {
            ancestors.clone_from(&parent.ancestors);
            ancestors.push(parent.id);
            // The point of finding C1-1: nothing appears beneath a
            // capability while it is being revoked.
            let under = ancestors.iter().find(|a| self.revoking.contains(a));
            assert!(
                under.is_none(),
                "a capability was derived beneath {under:?}, which is being revoked"
            );
        }
        let id = self.next;
        self.next += 1;
        if let Some(space) = from.and_then(|p| self.bound.get(&p.id)).copied() {
            self.bound.insert(id, space);
        }
        if let Some(frame) = from.and_then(|p| self.tickets.get(&p.id)).copied() {
            self.tickets.insert(id, frame);
        }
        assert!(self.at.insert(at, Line { id, ancestors }).is_none());
    }

    fn id(&self, r: SlotRef) -> Option<u64> {
        self.at.get(&r).map(|l| l.id)
    }

    /// Usable capabilities derived from `id`. No exemptions: after a
    /// revoke there are none, whatever else is going on (finding C2-1).
    fn survivors(&self, s: &S, id: u64) -> Vec<SlotRef> {
        self.at
            .iter()
            .filter(|(r, line)| line.ancestors.contains(&id) && usable(s, **r))
            .map(|(r, _)| *r)
            .collect()
    }

    /// Apply `op` to the model and to the record, and check the result.
    fn apply(&mut self, s: &mut S, op: Op, budget: u32) -> Result<Progress, Error> {
        let done = |r: Result<(), Error>| r.map(|()| Progress::Done);
        let result = match op {
            Op::Retype(u, kind, bits, dsts, n) => {
                let r = s.retype(u, kind, bits, &dsts[..n]);
                // Finding C4-1: authority is not made from memory.
                if kind.is_control() || kind == Kind::DmaDomain {
                    assert!(r.is_err(), "{kind:?} made from untyped memory");
                }
                if r.is_ok() {
                    let from = self.at.get(&u).cloned().unwrap();
                    for d in &dsts[..n] {
                        self.create(*d, Some(&from));
                        // A new object, whatever had this number before.
                        let obj = s.cap(*d).unwrap().unwrap().obj;
                        *self.made.entry(obj).or_default() += 1;
                        assert!(
                            !self.sealed.contains_key(&obj),
                            "{obj:?} was made anew while a sealed frame"
                        );
                        assert!(!s.is_sealed(obj));
                    }
                }
                done(r)
            }
            Op::Copy(a, b, rights) => {
                // The unbound grant is passed on by its owner only.
                let handed = matches!(s.cap(a), Ok(Some(c)) if c.kind == Kind::ExecGrant
                    && c.bound.is_none() && c.ticket.is_none() && !c.rights.contains(Rights::REVOKE));
                let r = s.copy(a, b, rights);
                assert!(!(handed && r.is_ok()), "a grant handed over was passed on");
                if r.is_ok() {
                    let from = self.at.get(&a).cloned().unwrap();
                    self.create(b, Some(&from));
                }
                done(r)
            }
            Op::CopyOwner(a, b, rights) => {
                // The unbound grant is passed on by its owner only.
                let handed = matches!(s.cap(a), Ok(Some(c)) if c.kind == Kind::ExecGrant
                    && c.bound.is_none() && c.ticket.is_none() && !c.rights.contains(Rights::REVOKE));
                let r = s.copy_owner(a, b, rights);
                assert!(!(handed && r.is_ok()), "a grant handed over was passed on");
                if r.is_ok() {
                    let from = self.at.get(&a).cloned().unwrap();
                    self.create(b, Some(&from));
                }
                done(r)
            }
            Op::Map(f, sp, access, grant) => {
                let r = s.map(f, sp, access, grant);
                match r {
                    Ok(()) => {
                        let obj = s.cap(f).unwrap().unwrap().obj;
                        assert!(self.maps.insert(f, (obj, access)).is_none());
                        if access == Access::Exec {
                            // Why it was allowed, by the test's record:
                            // the grant is a ticket for this very frame,
                            // or it is bound to this address space.
                            // Nothing else runs (C4-1, C4-2, C5-1, C6-1).
                            let grant = grant.and_then(|g| self.id(g));
                            self.via.insert(f, grant.unwrap());
                            let fits = grant
                                .and_then(|g| self.bound.get(&g))
                                .is_some_and(|space| *space == s.cap(sp).unwrap().unwrap().obj);
                            let this = (obj, self.made.get(&obj).copied().unwrap_or(0));
                            let vouched = grant.and_then(|g| self.tickets.get(&g)) == Some(&this);
                            if vouched {
                                assert!(self.sealed.contains_key(&obj));
                                self.cover.exec_endorsed += 1;
                            } else {
                                assert!(fits, "{f:?} run with no ticket and no fitting grant");
                            }
                        }
                        if access == Access::Exec {
                            self.cover.exec_maps += 1;
                            if !self.sealed.contains_key(&obj) {
                                self.cover.exec_unsealed += 1;
                            }
                        }
                    }
                    Err(Error::Sealed) => self.cover.writes_refused_sealed += 1,
                    Err(Error::MappingConflict) => self.cover.conflicts += 1,
                    Err(_) => {}
                }
                done(r)
            }
            Op::Unmap(f) => {
                let r = s.unmap(f);
                if r.is_ok() {
                    assert!(self.maps.remove(&f).is_some());
                    self.via.remove(&f);
                }
                done(r)
            }
            Op::Seal(f) => {
                let owner = matches!(s.cap(f), Ok(Some(c)) if c.rights.contains(Rights::REVOKE));
                let r = s.seal(f);
                match r {
                    Ok(()) => {
                        assert!(owner, "sealed by someone who is not an owner");
                        let obj = s.cap(f).unwrap().unwrap().obj;
                        let v = s.frame_version(obj).unwrap();
                        self.sealed.entry(obj).or_insert(v);
                    }
                    Err(Error::MappingConflict) => self.cover.seals_refused += 1,
                    Err(_) => {}
                }
                done(r)
            }
            Op::Bind(g, sp, d) => {
                let r = s.bind_grant(g, sp, d);
                if r.is_ok() {
                    let from = self.at.get(&g).cloned().unwrap();
                    assert!(
                        !self.bound.contains_key(&from.id),
                        "a bound grant was bound again"
                    );
                    self.create(d, Some(&from));
                    let space = s.cap(sp).unwrap().unwrap().obj;
                    self.bound.insert(self.id(d).unwrap(), space);
                }
                done(r)
            }
            Op::Endorse(f, g, d) => {
                let r = s.endorse(f, g, d);
                if r.is_ok() {
                    // A ticket hangs under the grant it was made with, so
                    // that taking the grant back takes the ticket back.
                    let from = self.at.get(&g).cloned().unwrap();
                    let obj = s.cap(f).unwrap().unwrap().obj;
                    assert!(self.sealed.contains_key(&obj), "an unsealed frame endorsed");
                    assert!(
                        !self.bound.contains_key(&from.id) && !self.tickets.contains_key(&from.id),
                        "endorsed with something that is not the unbound grant"
                    );
                    self.create(d, Some(&from));
                    let this = (obj, self.made.get(&obj).copied().unwrap_or(0));
                    self.tickets.insert(self.id(d).unwrap(), this);
                }
                done(r)
            }
            Op::MakeDomain(u, c, d) => {
                let r = s.make_dma_domain(u, c, d);
                if r.is_ok() {
                    let from = self.at.get(&u).cloned().unwrap();
                    self.create(d, Some(&from));
                    let obj = s.cap(d).unwrap().unwrap().obj;
                    *self.made.entry(obj).or_default() += 1;
                }
                done(r)
            }
            Op::MapTable(t, sp) => {
                let empty = matches!(s.cap(t), Ok(Some(c)) if s.table_entries(c.obj) == Some(0));
                let r = s.map_table(t, sp);
                if r.is_ok() {
                    assert!(empty, "a table installed with entries in it");
                    let table = s.cap(t).unwrap().unwrap().obj;
                    let space = s.cap(sp).unwrap().unwrap().obj;
                    assert_eq!(s.table_of(space), Some(table));
                }
                done(r)
            }
            Op::UnmapTable(t) => {
                let r = s.unmap_table(t);
                if r.is_ok() {
                    let table = s.cap(t).unwrap().unwrap().obj;
                    assert_eq!(s.table_entries(table), Some(0));
                }
                done(r)
            }
            Op::Store(f) => {
                let r = s.store(f);
                match (r, self.maps.get(&f)) {
                    (Ok(()), Some((obj, access))) => {
                        assert_eq!(*access, Access::Write, "a store through {f:?}");
                        assert!(
                            !self.sealed.contains_key(obj),
                            "a store to sealed frame {obj:?}"
                        );
                    }
                    (Ok(()), None) => panic!("a store through {f:?}, which maps nothing"),
                    (Err(_), _) => self.cover.stores_refused += 1,
                }
                done(r)
            }
            Op::Mint(a, b, rights, badge) => {
                let r = s.mint(a, b, rights, badge);
                if r.is_ok() {
                    let from = self.at.get(&a).cloned().unwrap();
                    self.create(b, Some(&from));
                }
                done(r)
            }
            Op::Move(a, b) => {
                let r = s.move_cap(a, b);
                if r.is_ok() {
                    let line = self.at.remove(&a).unwrap();
                    assert!(self.at.insert(b, line).is_none());
                    // The mapping goes with the capability.
                    if let Some(m) = self.maps.remove(&a) {
                        self.maps.insert(b, m);
                    }
                    if let Some(g) = self.via.remove(&a) {
                        self.via.insert(b, g);
                    }
                }
                done(r)
            }
            Op::Abort(a) => {
                if s.is_revoking(a) == Ok(true) {
                    self.given_up += 1;
                }
                let r = s.abort_revoke(a);
                if r.is_ok() {
                    if let Some(id) = self.id(a) {
                        self.revoking.remove(&id);
                    }
                }
                done(r)
            }
            Op::Delete(a) => {
                let before = self.id(a);
                // An untyped capability that could make objects takes what
                // was made through it along.
                let takes_descendants = matches!(s.cap(a), Ok(Some(c))
                    if c.kind == Kind::Untyped && c.rights.contains(Rights::REVOKE));
                let r = s.delete(a, budget);
                if r == Ok(Progress::Done) {
                    assert!(!s.holds(a), "{a:?} deleted but still there");
                    if let (Some(id), true) = (before, takes_descendants) {
                        self.revoking.remove(&id);
                        let left = self.survivors(s, id);
                        assert!(left.is_empty(), "{left:?} survived the delete of {a:?}");
                    }
                }
                r
            }
            Op::Revoke(a) => {
                let before = self.id(a);
                let r = s.revoke(a, budget);
                if r == Ok(Progress::Done) {
                    let id = before.unwrap();
                    self.revoking.remove(&id);
                    let left = self.survivors(s, id);
                    assert!(left.is_empty(), "{left:?} survived the revoke of {a:?}");
                    if usable(s, a) {
                        assert_eq!(s.has_children(a), Ok(false));
                        assert_eq!(s.is_revoking(a), Ok(false));
                    }
                }
                r
            }
        };
        if result == Err(Error::RevokeInProgress) {
            self.refused += 1;
        }
        self.sync(s);
        result
    }

    /// Bring the record up to date with what the model removed, and compare
    /// the two.
    fn sync(&mut self, s: &S) {
        self.at.retain(|r, _| s.holds(*r));
        let ids: HashMap<u64, SlotRef> = self.at.iter().map(|(r, l)| (l.id, *r)).collect();
        for r in all_slots() {
            assert_eq!(s.holds(r), self.at.contains_key(&r), "{r:?}");
        }
        self.check_frames(s);
        // A revoke in progress shows as a mark on the slot. One that the
        // model started on its own (deleting an untyped capability) counts.
        for (r, line) in &self.at {
            if s.is_revoking(*r) == Ok(true) {
                self.revoking.insert(line.id);
            }
        }
        // A revoke that is no longer marked is over: finished, given up, or
        // its capability is gone.
        self.revoking.retain(|id| {
            ids.get(id)
                .is_some_and(|r| s.is_revoking(*r) != Ok(false) && s.holds(*r))
        });
        // The model's tree against the record, exactly: a capability hangs
        // under the nearest capability it was derived from that still
        // exists. Nothing ever changes place. (Only a zombie, which no
        // longer is a capability anyone can use, may have been set aside.)
        for (r, line) in &self.at {
            if s.is_zombie(*r) == Ok(true) {
                continue;
            }
            let nearest = line
                .ancestors
                .iter()
                .rev()
                .find_map(|a| ids.get(a))
                .copied();
            assert_eq!(
                s.parent_of(*r).unwrap(),
                nearest,
                "{r:?} does not hang under the nearest capability it came from"
            );
        }
    }
}

impl Ghost {
    /// The frame rules, from the test's own record of what was mapped and
    /// sealed: findings H1 and H2.
    fn check_frames(&mut self, s: &S) {
        // Authority over execution comes from the one grant made at boot,
        // and a capability's binding is what it was made with: binding one
        // never changes another (findings C4-1, C4-2).
        for (r, line) in &self.at {
            let Ok(Some(c)) = s.cap(*r) else { continue };
            if c.kind == Kind::ExecGrant {
                assert_eq!(c.obj, ObjId(OBJS as u16 - 1), "a second ExecGrant object");
            }
            assert_eq!(
                c.bound.map(|b| b.0),
                self.bound.get(&line.id).copied(),
                "the binding of {r:?}"
            );
            assert_eq!(
                c.ticket.map(|t| t.0),
                self.tickets.get(&line.id).map(|t| t.0),
                "the ticket in {r:?}"
            );
        }
        // A mapping lasts exactly as long as the capability it was made
        // through.
        // An executable one also only as long as the ticket or grant that
        // allowed it (finding C7-1).
        let alive: HashSet<u64> = self.at.values().map(|l| l.id).collect();
        let via = &self.via;
        self.maps
            .retain(|r, _| s.holds(*r) && via.get(r).is_none_or(|g| alive.contains(g)));
        let maps = &self.maps;
        self.via.retain(|r, _| maps.contains_key(r));
        // One executable mapping per ticket or grant.
        let mut used = HashSet::new();
        for g in self.via.values() {
            assert!(used.insert(*g), "two executable mappings through one grant");
        }
        for r in all_slots() {
            if let Ok(m) = s.mapping(r) {
                assert_eq!(
                    m.map(|m| m.access),
                    self.maps.get(&r).map(|(_, a)| *a),
                    "the mapping through {r:?}"
                );
            }
        }
        // A sealed frame stays sealed, with the content it had, until the
        // object is gone.
        self.sealed.retain(|obj, _| s.frame_version(*obj).is_some());
        for (obj, v) in &self.sealed {
            assert!(s.is_sealed(*obj), "{obj:?} is no longer sealed");
            assert_eq!(
                s.frame_version(*obj),
                Some(*v),
                "sealed frame {obj:?} changed"
            );
            self.cover.sealed_then_checked += 1;
        }
        // Per frame: never writable and executable at once, and never
        // writable once sealed. Mappings into an address space that is
        // gone are counted too; that only makes the check stricter.
        let mut writable = HashSet::new();
        let mut executable = HashSet::new();
        for (obj, access) in self.maps.values() {
            match access {
                Access::Write => writable.insert(*obj),
                Access::Exec => executable.insert(*obj),
                Access::Read => false,
            };
        }
        for obj in &writable {
            assert!(
                !executable.contains(obj),
                "{obj:?} is writable and executable"
            );
            assert!(!self.sealed.contains_key(obj), "sealed {obj:?} is writable");
        }
    }
}

fn steps_per_seed() -> u64 {
    std::env::var("COLUMEN_FUZZ_STEPS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(6_000)
}

fn live_objects(s: &S) -> usize {
    (0..OBJS as u16)
        .filter(|o| s.object_kind(ObjId(*o)).is_some())
        .count()
}

fn run_random(first_seed: u64, heavy: bool) -> ([u64; 17], Cover) {
    let mut done = [0u64; 17];
    let mut cover = Cover::default();
    let mut preempted = 0u64;
    let mut reboots = 0u64;
    let mut refused = 0u64;
    let mut given_up = 0u64;
    let mut zombies_seen = 0u64;
    let mut barren_restarts = 0u64;
    for seed in first_seed..first_seed + 8 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut s = S::boot_full(20).unwrap();
        let mut ghost = Ghost::boot();
        for step in 0..steps_per_seed() {
            // If the root CNode is gone or going, nothing is reachable.
            if s.cap(S::ROOT_CNODE_SLOT).is_err() {
                if rng.below(4) == 0 {
                    assert_eq!(s.settle(BIG), Ok(Progress::Done));
                    ghost.sync(&s);
                    s.check().unwrap();
                    assert!(s.is_quiescent());
                }
                if s.is_quiescent() && (live_objects(&s) == 0 || rng.below(50) == 0) {
                    refused += ghost.refused;
                    given_up += ghost.given_up;
                    cover.add(ghost.cover);
                    s = S::boot_full(20).unwrap();
                    ghost = Ghost::boot();
                    reboots += 1;
                }
            }
            // Nor can anything new be made once every untyped capability
            // is gone; do not linger in such a state.
            let barren =
                !all_slots().any(|r| matches!(s.cap(r), Ok(Some(c)) if c.kind == Kind::Untyped));
            // The frame-heavy run needs the boot grant to do anything.
            let barren = barren
                || (heavy
                    && !all_slots().any(|r| {
                        matches!(s.cap(r), Ok(Some(c)) if c.kind == Kind::ExecGrant
                            && c.bound.is_none() && c.ticket.is_none() && c.rights.contains(Rights::REVOKE))
                    }));
            if barren && rng.below(10) == 0 {
                refused += ghost.refused;
                given_up += ghost.given_up;
                cover.add(ghost.cover);
                s = S::boot_full(20).unwrap();
                ghost = Ghost::boot();
                barren_restarts += 1;
            }
            let op = if heavy {
                frame_heavy_op(&s, &mut rng)
            } else {
                random_op(&s, &mut rng)
            };
            let budget = rng.pick(&[0, 1, 1, 2, 3, 7, BIG, BIG]);
            let r = ghost.apply(&mut s, op, budget);
            if let Err(v) = s.check() {
                panic!("seed {seed} step {step}: {v:?} after {op:?} (budget {budget}) -> {r:?}");
            }
            if !s.is_quiescent() {
                zombies_seen += 1;
            }
            match r {
                Err(Error::Internal) => panic!("seed {seed} step {step}: internal error on {op:?}"),
                Ok(Progress::Done) => done[label(op)] += 1,
                Ok(Progress::Preempted) => {
                    preempted += 1;
                    // Often drive the same operation to its end one step at
                    // a time; otherwise let other operations cut in. A
                    // revoke is rarely abandoned: while one is left hanging
                    // on the boot untyped nothing at all can be derived.
                    let abandon = if matches!(op, Op::Revoke(_)) { 4 } else { 2 };
                    if rng.below(abandon) != 0 {
                        let mut finished = false;
                        for _ in 0..100_000 {
                            let again = ghost.apply(&mut s, op, 1);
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
        refused += ghost.refused;
        given_up += ghost.given_up;
        cover.add(ghost.cover);
    }
    // The frame-heavy mix deletes and revokes less; what it must cover is
    // checked by its caller.
    if !heavy {
        assert!(preempted > 200, "only {preempted} preemptions");
        assert!(reboots > 0, "the root CNode was never destroyed");
        assert!(barren_restarts > 0, "the last untyped was never deleted");
        assert!(refused > 50, "only {refused} derivations met a revoke");
        assert!(given_up > 20, "only {given_up} revokes were given up");
        assert!(
            zombies_seen > 200,
            "only {zombies_seen} steps with a zombie"
        );
    }
    (done, cover)
}

/// Any sequence of operations, with any budgets and any interleaving of
/// preempted operations, keeps every invariant, agrees with the test's own
/// record of derivations, never reports an internal error, and can always
/// be driven to completion.
#[test]
fn random_sequences_keep_every_invariant() {
    let (done, _) = run_random(1, false);
    // The run means nothing unless every operation actually happened.
    // (The frame operations get their own run below.)
    for (i, n) in done.iter().enumerate().take(8) {
        assert!(*n > 200, "operation {i} completed only {n} times: {done:?}");
    }
}

/// The same, with a mix of operations that keeps frames, address spaces
/// and grants alive long enough to meet every frame rule (findings H1, H2).
#[test]
fn random_frame_sequences_keep_every_invariant() {
    let (done, cover) = run_random(100, true);
    for (i, n) in done.iter().enumerate().skip(7) {
        // Binding a grant and making a DMA domain each need the one
        // control capability, so they are rarer.
        let least = if i == 11 || i >= 13 { 50 } else { 100 };
        assert!(
            *n > least,
            "operation {i} completed only {n} times: {done:?}"
        );
    }
    // Nor do the frame rules mean anything unless each one was met.
    assert!(cover.exec_maps > 50, "{cover:?}");
    assert!(cover.exec_unsealed > 10, "{cover:?}");
    assert!(cover.exec_endorsed > 50, "{cover:?}");
    assert!(cover.stores_refused > 50, "{cover:?}");
    assert!(cover.seals_refused > 20, "{cover:?}");
    assert!(cover.writes_refused_sealed > 20, "{cover:?}");
    assert!(cover.conflicts > 20, "{cover:?}");
    assert!(cover.sealed_then_checked > 200, "{cover:?}");
}

/// A revoke finishes within a number of steps fixed by the size of the
/// capability space, whatever anyone else does between its steps. (Review
/// finding C1-1: it used to be possible to keep it running for ever.)
#[test]
fn a_revoke_finishes_whatever_others_do() {
    // Each step removes a capability, hands one capability's children up,
    // moves a destruction cursor on, or takes a CNode off a list.
    let bound = 3 * OBJS * CN + 3 * OBJS + 16;
    let mut real = 0u64;
    let mut longest = 0usize;
    for seed in 200..=207u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut s = S::boot_full(20).unwrap();
        let mut ghost = Ghost::boot();
        for step in 0..steps_per_seed() / 2 {
            if s.cap(S::ROOT_CNODE_SLOT).is_err() {
                s = S::boot_full(20).unwrap();
                ghost = Ghost::boot();
            }
            // Build with everything but revoke, never preempted.
            let op = random_op(&s, &mut rng);
            if !matches!(op, Op::Revoke(_)) {
                let _ = ghost.apply(&mut s, op, BIG);
            }
            if rng.below(12) != 0 {
                continue;
            }
            let Some(target) = full_slot(&s, &mut rng) else {
                continue;
            };
            let had_children = s.has_children(target) == Ok(true);
            let mut calls = 0usize;
            loop {
                let r = ghost.apply(&mut s, Op::Revoke(target), 1);
                s.check().unwrap();
                calls += 1;
                match r {
                    Ok(Progress::Preempted) => {}
                    Ok(Progress::Done) => {
                        if had_children {
                            real += 1;
                        }
                        break;
                    }
                    // Refused, or the others removed the slot meanwhile.
                    Err(Error::Internal) => panic!("seed {seed} step {step}: internal error"),
                    Err(_) => break,
                }
                assert!(
                    calls <= bound,
                    "seed {seed} step {step}: revoke of {target:?} still running after {calls} steps"
                );
                // The others: anything at all, with any budget.
                for _ in 0..rng.below(4) {
                    // (Not giving up the revoke: only the kernel does that,
                    // when the revoker's own thread is stopped.)
                    let hostile = match random_op(&s, &mut rng) {
                        Op::Abort(a) => Op::Delete(a),
                        other => other,
                    };
                    let budget = rng.pick(&[0, 1, 2, 5, BIG]);
                    let r = ghost.apply(&mut s, hostile, budget);
                    assert_ne!(r, Err(Error::Internal));
                    s.check().unwrap();
                }
            }
            longest = longest.max(calls);
            // Tidy up what the others left half done.
            assert_eq!(s.settle(BIG), Ok(Progress::Done));
            ghost.sync(&s);
            s.check().unwrap();
        }
    }
    assert!(real > 100, "only {real} revokes with something to revoke");
    assert!(longest > 5, "no revoke took more than {longest} steps");
}
