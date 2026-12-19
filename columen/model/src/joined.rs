//! The capability model run by several cores (kernel spec §5.5 with
//! §3.3 and §3.6): the join of [`State`] and the rules that
//! [`Machine`](crate::Machine) enumerates.
//!
//! [`State`] treats the removal of a mapping as instant, and an object as
//! gone the moment its last capability is. With more than one core
//! neither is true: a core may hold the translation of a removed mapping
//! until it has been told to forget it. Here every operation of the
//! capability model is a kernel call made by a core, and each core has a
//! TLB. The rules are the ones of §5.5, applied to the real operations:
//!
//! - **A call that removes mappings does its work on the capabilities in
//!   the same locked section**, takes the mappings out of the tables,
//!   leaves a record naming them for the other cores, and waits for the
//!   answers. The capabilities are gone at once, so nobody can map
//!   through them again while the caller waits: a revoke cannot be made
//!   to go round for ever by a cell that maps again each time (review
//!   finding C23-1).
//! - **A frame named by a record is held.** Its object, and so its
//!   memory, stays until the record is retired, even when no capability
//!   names it any more. So memory is never handed out again while a core
//!   or a device can still reach it.
//! - **A record names a bounded number of mappings.** A call that would
//!   remove more does as many steps of its work as fit, returns
//!   "preempted" after the wait, and is made again.
//! - **`Seal` and a writable or executable `Map` return "busy" while a
//!   record names a mapping of the frame that would have ruled them
//!   out.**
//! - **Destroying an address space or a DMA domain is one record for the
//!   whole of it**, and a mapping into a destroyed one is not let go of
//!   while that record is unanswered.
//! - **The IOMMU is a party.** A record that names a device mapping, or
//!   a destroyed DMA domain, also waits for the IOMMU to answer.
//!
//! One locked section is one step here. How the lock is taken and how a
//! core waits is [`Machine`](crate::Machine)'s subject and is not
//! repeated. Also left out: addresses (each mapping is told from the
//! others by the capability it was made through), translation tables as
//! installed objects, and which address space a core runs in (a core may
//! load any live mapping).

use crate::state::{Access, Error, Kind, ObjId, Progress, Rights, SlotRef, State};

/// Translations a core can hold.
const TLB: usize = 2;
/// Mappings one invalidation record can name.
const BATCH: usize = 2;
/// The most steps of a `Delete` or `Revoke` tried one by one when the
/// whole call would remove more mappings than a record names.
const MAX_SEARCH: u32 = 64;

/// A translation: a frame reachable in an address space with an access.
/// The birth stamps tell an object from a later one in the same place.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Translation {
    /// The frame object.
    pub frame: ObjId,
    frame_born: u64,
    /// The address space.
    pub space: ObjId,
    space_born: u64,
    /// The access.
    pub access: Access,
    /// Whether this is a device's translation, in a DMA domain.
    pub dma: bool,
    /// The birth stamp of the capability the mapping was made through.
    /// It stands for the address: two mappings of one frame in one
    /// address space are two translations (review finding C23-2).
    made: u64,
}

/// A kernel call: an operation of the capability model.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[allow(missing_docs)]
pub enum KernelCall {
    /// `Retype` of one object.
    Retype {
        untyped: SlotRef,
        kind: Kind,
        size_bits: u8,
        dst: SlotRef,
    },
    /// `Copy`.
    Copy {
        src: SlotRef,
        dst: SlotRef,
        mask: Rights,
    },
    /// `Move`.
    Move { src: SlotRef, dst: SlotRef },
    /// `Delete`, with a step budget.
    Delete { slot: SlotRef, budget: u32 },
    /// `Revoke`, with a step budget.
    Revoke { slot: SlotRef, budget: u32 },
    /// `Frame.Map`.
    Map {
        frame: SlotRef,
        space: SlotRef,
        access: Access,
        grant: Option<SlotRef>,
    },
    /// `Frame.Unmap`.
    Unmap { frame: SlotRef },
    /// `Frame.Seal`.
    Seal { frame: SlotRef },
    /// `ExecGrant.Endorse`.
    Endorse {
        frame: SlotRef,
        grant: SlotRef,
        dst: SlotRef,
    },
}

/// One thing that happens. Steps of different cores interleave freely.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum JoinStep {
    /// A core that is not waiting makes a kernel call: the whole locked
    /// section.
    Call {
        /// The core.
        core: usize,
        /// The call.
        call: KernelCall,
    },
    /// A core in user mode misses in its TLB and the hardware loads the
    /// mapping made through the capability in `slot`, if it is live.
    Touch {
        /// The core.
        core: usize,
        /// The frame capability whose mapping is loaded.
        slot: SlotRef,
    },
    /// A device reaches a frame through the device mapping made through
    /// the capability in `slot`, and the IOMMU caches the translation.
    DeviceTouch {
        /// The frame capability whose device mapping is loaded.
        slot: SlotRef,
    },
    /// A core serves the invalidation requests it has.
    Serve {
        /// The core.
        core: usize,
    },
    /// The IOMMU completes the invalidations asked of it.
    IommuServe,
    /// A core that was waiting for answers has them all, retires its
    /// record and returns to user mode: with the call complete, or with
    /// "preempted" if there is more of it to do.
    Resume {
        /// The core.
        core: usize,
    },
}

/// What a step did.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum JoinOutcome {
    /// The call is complete.
    Done,
    /// The capability model refused the call; nothing changed.
    Refused(Error),
    /// A record is in the way of `Seal`, `Map` or `Unmap`; nothing
    /// changed and the caller may call again.
    Busy,
    /// The call cannot go on yet (a record names what it would destroy or
    /// let go of), or it has done part of its work; the same call made
    /// again continues.
    Preempted,
    /// Mappings were removed; the core waits for the other cores.
    Waiting,
    /// The translation is now in the core's TLB.
    Loaded,
    /// There is no live mapping to load.
    Fault,
    /// The step happened.
    Stepped,
}

/// The rules, each of which can be switched off to show what it is for.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct JoinRules {
    /// Removed mappings are told to the other cores and waited for
    /// before the call does anything else.
    pub shoot_down: bool,
    /// `Seal` and conflicting `Map` are held back by a record that names
    /// the frame.
    pub linger_blocks: bool,
    /// A frame object named by a record is held until the record is
    /// retired.
    pub hold_frames: bool,
    /// A mapping into a destroyed address space is not let go of while
    /// that address space's record is unanswered.
    pub dead_waits: bool,
    /// A record that names a device mapping waits for the IOMMU.
    pub iommu_answers: bool,
}

impl JoinRules {
    /// The rules of the kernel spec.
    pub const SPEC: JoinRules = JoinRules {
        shoot_down: true,
        linger_blocks: true,
        hold_frames: true,
        dead_waits: true,
        iommu_answers: true,
    };
}

/// A broken invariant of the joined model.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum JoinBroken {
    /// The capability model's own invariants do not hold.
    Capabilities,
    /// A core holds a translation that is neither a live mapping nor
    /// named by a record that still waits for that core.
    StaleEntry,
    /// A core holds a translation to a frame object that no longer
    /// exists: its memory may be anything now.
    FreedFrame,
    /// A core can write a sealed frame.
    SealedWritable,
    /// A frame can be written by one party and run by another, at least
    /// one of them through a TLB.
    WritableAndExecutable,
    /// Records, requests and the cores' states disagree.
    Requests,
}

/// Why a step could not happen.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum JoinError {
    /// The step is not possible in this state; nothing changed.
    NotEnabled,
    /// The model itself is broken.
    Internal,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Record<const O: usize, const K: usize> {
    /// The mappings removed.
    mappings: [Option<Translation>; BATCH],
    /// The address spaces destroyed, by object, with their birth stamps.
    spaces: [Option<u64>; O],
    /// The cores that have not answered yet.
    waiting: [bool; K],
    /// Whether the IOMMU has yet to answer.
    iommu: bool,
    /// What the call returns when the wait is over.
    then: Progress,
}

impl<const O: usize, const K: usize> Record<O, K> {
    fn active(&self) -> bool {
        self.iommu || self.waiting.iter().any(|w| *w)
    }

    fn names_space(&self, space: ObjId, born: u64) -> bool {
        self.spaces.get(usize::from(space.0)).copied().flatten() == Some(born)
    }

    fn covers(&self, t: &Translation) -> bool {
        self.mappings.iter().flatten().any(|m| m == t) || self.names_space(t.space, t.space_born)
    }
}

/// `K` cores running the capability model `State<O, CN>`.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Joined<const O: usize, const CN: usize, const K: usize> {
    caps: State<O, CN>,
    rules: JoinRules,
    tlbs: [[Option<Translation>; TLB]; K],
    /// The translations the IOMMU caches for devices.
    iotlb: [Option<Translation>; TLB],
    /// Each core's record; a core with a record is waiting in the kernel.
    records: [Option<Record<O, K>>; K],
}

fn permits(held: Access, wanted: Access) -> bool {
    held == wanted || wanted == Access::Read
}

impl<const O: usize, const CN: usize, const K: usize> Joined<O, CN, K> {
    /// `K` cores with empty TLBs on a capability state.
    #[must_use]
    pub const fn new(caps: State<O, CN>, rules: JoinRules) -> Self {
        Self {
            caps,
            rules,
            tlbs: [[None; TLB]; K],
            iotlb: [None; TLB],
            records: [None; K],
        }
    }

    /// The capability state.
    #[must_use]
    pub const fn caps(&self) -> &State<O, CN> {
        &self.caps
    }

    /// Whether a core holds a translation of the frame with an access
    /// that allows `wanted`.
    #[must_use]
    pub fn holds(&self, core: usize, frame: ObjId, wanted: Access) -> bool {
        self.tlbs.get(core).is_some_and(|tlb| {
            tlb.iter()
                .flatten()
                .any(|t| t.frame == frame && permits(t.access, wanted))
        })
    }

    /// Whether a device can reach the frame with an access that allows
    /// `wanted`, through a translation the IOMMU caches.
    #[must_use]
    pub fn device_holds(&self, frame: ObjId, wanted: Access) -> bool {
        self.iotlb
            .iter()
            .flatten()
            .any(|t| t.frame == frame && permits(t.access, wanted))
    }

    /// Whether a core is waiting in the kernel for answers.
    #[must_use]
    pub fn is_waiting(&self, core: usize) -> bool {
        self.records.get(core).is_some_and(Option::is_some)
    }

    /// Whether no core waits and no request is unserved.
    #[must_use]
    pub fn is_quiescent(&self) -> bool {
        self.records.iter().all(Option::is_none)
    }

    /// The translation a mapping record stands for, and whether the
    /// address space or DMA domain it names still exists. `None` for an
    /// empty slot and a capability without a mapping.
    fn translation(caps: &State<O, CN>, slot: SlotRef) -> Option<(Translation, bool)> {
        let (m, frame) = caps.recorded_mapping(slot)?;
        let frame_born = caps.objs.get(usize::from(frame.0))?.born;
        let made = caps
            .slots
            .get(usize::from(slot.cnode.0))?
            .get(usize::from(slot.index))?
            .born;
        Some((
            Translation {
                frame,
                frame_born,
                space: m.space,
                space_born: m.space_born,
                access: m.access,
                dma: m.dma,
                made,
            },
            caps.mapping_live(&m),
        ))
    }

    /// Every slot of every CNode, live or dying.
    fn slots() -> impl Iterator<Item = SlotRef> {
        (0..O).flat_map(|o| {
            (0..CN).filter_map(move |i| {
                Some(SlotRef {
                    cnode: ObjId(u16::try_from(o).ok()?),
                    index: u16::try_from(i).ok()?,
                })
            })
        })
    }

    fn recorded(caps: &State<O, CN>) -> impl Iterator<Item = (SlotRef, Translation, bool)> + '_ {
        Self::slots().filter_map(|s| Self::translation(caps, s).map(|(t, live)| (s, t, live)))
    }

    fn is_mapped(caps: &State<O, CN>, t: &Translation) -> bool {
        Self::recorded(caps).any(|(_, other, live)| live && other == *t)
    }

    fn active(&self) -> impl Iterator<Item = &Record<O, K>> {
        self.records.iter().flatten().filter(|r| r.active())
    }

    fn frame_of(&self, slot: SlotRef) -> Option<(ObjId, u64)> {
        let cap = self.caps.cap(slot).ok().flatten()?;
        if cap.kind != Kind::Frame {
            return None;
        }
        Some((cap.obj, self.caps.objs.get(usize::from(cap.obj.0))?.born))
    }

    /// Whether an unanswered record names a removed mapping of the frame
    /// with the access given.
    fn lingers(&self, frame: (ObjId, u64), access: Access) -> bool {
        self.active().any(|r| {
            r.mappings
                .iter()
                .flatten()
                .any(|m| m.frame == frame.0 && m.frame_born == frame.1 && m.access == access)
        })
    }

    fn apply(caps: &mut State<O, CN>, call: KernelCall) -> Result<Progress, Error> {
        let done = |r: Result<(), Error>| r.map(|()| Progress::Done);
        match call {
            KernelCall::Retype {
                untyped,
                kind,
                size_bits,
                dst,
            } => done(caps.retype(untyped, kind, size_bits, &[dst])),
            KernelCall::Copy { src, dst, mask } => done(caps.copy(src, dst, mask)),
            KernelCall::Move { src, dst } => done(caps.move_cap(src, dst)),
            KernelCall::Delete { slot, budget } => caps.delete(slot, budget),
            KernelCall::Revoke { slot, budget } => caps.revoke(slot, budget),
            KernelCall::Map {
                frame,
                space,
                access,
                grant,
            } => done(caps.map(frame, space, access, grant)),
            KernelCall::Unmap { frame } => done(caps.unmap(frame)),
            KernelCall::Seal { frame } => done(caps.seal(frame)),
            KernelCall::Endorse { frame, grant, dst } => done(caps.endorse(frame, grant, dst)),
        }
    }

    /// Take one step.
    ///
    /// # Errors
    /// `NotEnabled` if the step cannot happen in this state (nothing has
    /// changed then), `Internal` if the model is broken.
    pub fn step(&mut self, step: JoinStep) -> Result<JoinOutcome, JoinError> {
        match step {
            JoinStep::Call { core, call } => {
                if core >= K || self.is_waiting(core) {
                    return Err(JoinError::NotEnabled);
                }
                self.call(core, call)
            }
            JoinStep::Touch { core, slot } => {
                if core >= K || self.is_waiting(core) {
                    return Err(JoinError::NotEnabled);
                }
                let Some((t, true)) = Self::translation(&self.caps, slot) else {
                    return Ok(JoinOutcome::Fault);
                };
                if t.dma {
                    return Ok(JoinOutcome::Fault);
                }
                Self::load(self.tlbs.get_mut(core).ok_or(JoinError::Internal)?, t)
            }
            JoinStep::DeviceTouch { slot } => {
                let Some((t, true)) = Self::translation(&self.caps, slot) else {
                    return Ok(JoinOutcome::Fault);
                };
                if !t.dma {
                    return Ok(JoinOutcome::Fault);
                }
                Self::load(&mut self.iotlb, t)
            }
            JoinStep::IommuServe => {
                let mut any = false;
                for record in self.records.iter_mut().flatten() {
                    if !record.iommu {
                        continue;
                    }
                    record.iommu = false;
                    any = true;
                    for held in &mut self.iotlb {
                        if held.is_some_and(|t| record.covers(&t)) {
                            *held = None;
                        }
                    }
                }
                if any {
                    Ok(JoinOutcome::Stepped)
                } else {
                    Err(JoinError::NotEnabled)
                }
            }
            JoinStep::Serve { core } => {
                let tlb = self.tlbs.get_mut(core).ok_or(JoinError::NotEnabled)?;
                let mut any = false;
                for record in self.records.iter_mut().flatten() {
                    let Some(flag) = record.waiting.get_mut(core) else {
                        return Err(JoinError::Internal);
                    };
                    if !*flag {
                        continue;
                    }
                    *flag = false;
                    any = true;
                    for held in tlb.iter_mut() {
                        if held.is_some_and(|t| record.covers(&t)) {
                            *held = None;
                        }
                    }
                }
                if any {
                    Ok(JoinOutcome::Stepped)
                } else {
                    Err(JoinError::NotEnabled)
                }
            }
            JoinStep::Resume { core } => {
                let place = self.records.get_mut(core).ok_or(JoinError::NotEnabled)?;
                let Some(record) = place.filter(|r| !r.active()) else {
                    return Err(JoinError::NotEnabled);
                };
                *place = None;
                if self.rules.hold_frames {
                    for m in record.mappings.iter().flatten() {
                        self.caps.let_go(m.frame).map_err(|_| JoinError::Internal)?;
                    }
                }
                Ok(match record.then {
                    Progress::Done => JoinOutcome::Done,
                    Progress::Preempted => JoinOutcome::Preempted,
                })
            }
        }
    }

    fn load(
        tlb: &mut [Option<Translation>; TLB],
        t: Translation,
    ) -> Result<JoinOutcome, JoinError> {
        if tlb.iter().flatten().any(|held| *held == t) {
            return Ok(JoinOutcome::Loaded);
        }
        // Into a free place, or over the oldest.
        tlb.rotate_left(1);
        *tlb.last_mut().ok_or(JoinError::Internal)? = Some(t);
        Ok(JoinOutcome::Loaded)
    }

    /// The live mappings a state has that another has not, up to a
    /// record's worth, and how many there are in all.
    fn removed(
        before: &State<O, CN>,
        after: &State<O, CN>,
    ) -> ([Option<Translation>; BATCH], usize) {
        let mut out = [None; BATCH];
        let mut count: usize = 0;
        for (_, t, live) in Self::recorded(before) {
            if !live || Self::recorded(after).any(|(_, other, _)| other == t) {
                continue;
            }
            if let Some(free) = out.iter_mut().find(|r| r.is_none()) {
                *free = Some(t);
            }
            count = count.saturating_add(1);
        }
        (out, count)
    }

    /// Run the call on a copy. A `Delete` or `Revoke` that would remove
    /// more mappings than a record names is cut down to as many of its
    /// steps as fit.
    fn attempt(&self, call: KernelCall) -> Result<(KernelCall, State<O, CN>, Progress), Error> {
        let mut after = self.caps.clone();
        let progress = Self::apply(&mut after, call)?;
        if Self::removed(&self.caps, &after).1 <= BATCH {
            return Ok((call, after, progress));
        }
        let (KernelCall::Delete { budget, .. } | KernelCall::Revoke { budget, .. }) = call else {
            return Err(Error::Internal);
        };
        let with = |b: u32| match call {
            KernelCall::Delete { slot, .. } => KernelCall::Delete { slot, budget: b },
            KernelCall::Revoke { slot, .. } => KernelCall::Revoke { slot, budget: b },
            other => other,
        };
        let mut best = None;
        for b in 1..budget.min(MAX_SEARCH) {
            let mut cut = self.caps.clone();
            let progress = Self::apply(&mut cut, with(b))?;
            if Self::removed(&self.caps, &cut).1 > BATCH {
                break;
            }
            best = Some((with(b), cut, progress));
        }
        best.ok_or(Error::Internal)
    }

    fn call(&mut self, core: usize, call: KernelCall) -> Result<JoinOutcome, JoinError> {
        // Rule 4: a removed mapping still counts until it is forgotten.
        if self.rules.linger_blocks {
            let in_the_way = match call {
                KernelCall::Seal { frame } => self
                    .frame_of(frame)
                    .is_some_and(|f| self.lingers(f, Access::Write)),
                KernelCall::Map {
                    frame,
                    access: Access::Write,
                    ..
                } => self
                    .frame_of(frame)
                    .is_some_and(|f| self.lingers(f, Access::Exec)),
                KernelCall::Map {
                    frame,
                    access: Access::Exec,
                    ..
                } => self
                    .frame_of(frame)
                    .is_some_and(|f| self.lingers(f, Access::Write)),
                _ => false,
            };
            if in_the_way {
                return Ok(JoinOutcome::Busy);
            }
        }
        let (call, after, progress) = match self.attempt(call) {
            Ok(found) => found,
            Err(Error::Internal) => return Err(JoinError::Internal),
            // Memory that only held frames take up is about to be free:
            // "busy", not "full" (review finding C24-1).
            Err(Error::NoMemory) if self.held_in(call) => return Ok(JoinOutcome::Busy),
            Err(e) => return Ok(JoinOutcome::Refused(e)),
        };
        let outcome = match progress {
            Progress::Done => JoinOutcome::Done,
            Progress::Preempted => JoinOutcome::Preempted,
        };
        // A mapping into a destroyed address space or DMA domain is not
        // let go of while that one's record is unanswered.
        if self.rules.dead_waits {
            let in_the_way = Self::recorded(&self.caps).any(|(_, t, live)| {
                !live
                    && !Self::recorded(&after).any(|(_, other, _)| other == t)
                    && self.active().any(|r| r.names_space(t.space, t.space_born))
            });
            if in_the_way {
                return Ok(if matches!(call, KernelCall::Unmap { .. }) {
                    JoinOutcome::Busy
                } else {
                    JoinOutcome::Preempted
                });
            }
        }
        if !self.rules.shoot_down {
            self.caps = after;
            return Ok(outcome);
        }
        let (mappings, _) = Self::removed(&self.caps, &after);
        // Address spaces and DMA domains the call destroys.
        let mut spaces = [None; O];
        let mut device = mappings.iter().flatten().any(|m| m.dma);
        for ((before, now), gone) in self
            .caps
            .objs
            .iter()
            .zip(after.objs.iter())
            .zip(spaces.iter_mut())
        {
            let destroyed = now.kind.is_none() || now.born != before.born;
            match before.kind {
                Some(Kind::AddressSpace) if destroyed => *gone = Some(before.born),
                Some(Kind::DmaDomain) if destroyed => {
                    *gone = Some(before.born);
                    device = true;
                }
                _ => {}
            }
        }
        if mappings.iter().all(Option::is_none) && spaces.iter().all(Option::is_none) {
            self.caps = after;
            return Ok(outcome);
        }
        // The frames stay until every party has answered, whatever
        // happens to their capabilities in this call or later.
        if self.rules.hold_frames {
            for m in mappings.iter().flatten() {
                self.caps.hold(m.frame).map_err(|_| JoinError::Internal)?;
            }
            // The same call again, on the real state, now that the frames
            // are held.
            let again = Self::apply(&mut self.caps, call).map_err(|_| JoinError::Internal)?;
            if again != progress {
                return Err(JoinError::Internal);
            }
        } else {
            self.caps = after;
        }
        self.post(core, mappings, spaces, device, progress)
    }

    /// Whether the call is a `Retype` from untyped memory in which a held
    /// frame lies, directly or in an untyped object made from it.
    fn held_in(&self, call: KernelCall) -> bool {
        let KernelCall::Retype { untyped, .. } = call else {
            return false;
        };
        let Some(source) = self.caps.cap(untyped).ok().flatten().map(|c| c.obj) else {
            return false;
        };
        self.caps.objs.iter().filter(|o| o.held > 0).any(|o| {
            let mut at = o.parent;
            // The chain of untyped parents is bounded by the object count.
            for _ in 0..O {
                match at {
                    Some(p) if p == source => return true,
                    Some(p) => at = self.caps.objs.get(usize::from(p.0)).and_then(|o| o.parent),
                    None => return false,
                }
            }
            false
        })
    }

    /// Leave a record for the other cores, forget what it names on this
    /// core, and wait.
    fn post(
        &mut self,
        core: usize,
        mappings: [Option<Translation>; BATCH],
        spaces: [Option<u64>; O],
        device: bool,
        then: Progress,
    ) -> Result<JoinOutcome, JoinError> {
        let mut waiting = [true; K];
        *waiting.get_mut(core).ok_or(JoinError::Internal)? = false;
        let record = Record {
            mappings,
            spaces,
            waiting,
            iommu: device && self.rules.iommu_answers,
            then,
        };
        for held in self.tlbs.get_mut(core).ok_or(JoinError::Internal)? {
            if held.is_some_and(|t| record.covers(&t)) {
                *held = None;
            }
        }
        let place = self.records.get_mut(core).ok_or(JoinError::Internal)?;
        if place.is_some() {
            return Err(JoinError::Internal);
        }
        *place = Some(record);
        Ok(JoinOutcome::Waiting)
    }

    /// Check every invariant.
    ///
    /// # Errors
    /// The first broken invariant found.
    pub fn check(&self) -> Result<(), JoinBroken> {
        self.caps.check().map_err(|_| JoinBroken::Capabilities)?;
        for (core, record) in self.records.iter().enumerate() {
            let Some(r) = record else { continue };
            // A core does not wait for itself, and a record says something.
            if r.waiting.get(core).copied() != Some(false)
                || (r.mappings.iter().all(Option::is_none) && r.spaces.iter().all(Option::is_none))
            {
                return Err(JoinBroken::Requests);
            }
        }
        // Each frame is held once for every record entry that names it.
        for (id, o) in self.caps.objs.iter().enumerate() {
            let named = self
                .records
                .iter()
                .flatten()
                .flat_map(|r| r.mappings.iter().flatten())
                .filter(|m| usize::from(m.frame.0) == id)
                .count();
            let expected = if self.rules.hold_frames { named } else { 0 };
            if usize::try_from(o.held).ok() != Some(expected) {
                return Err(JoinBroken::Requests);
            }
        }
        // The cores, and the IOMMU as one more holder of translations.
        let parties = self
            .tlbs
            .iter()
            .enumerate()
            .map(|(core, tlb)| (Some(core), tlb))
            .chain(core::iter::once((None, &self.iotlb)));
        for (party, tlb) in parties {
            for t in tlb.iter().flatten() {
                let frame = self.caps.objs.get(usize::from(t.frame.0));
                let alive =
                    frame.is_some_and(|o| o.kind == Some(Kind::Frame) && o.born == t.frame_born);
                if !alive {
                    return Err(JoinBroken::FreedFrame);
                }
                let known = self.records.iter().flatten().any(|r| {
                    r.covers(t)
                        && match party {
                            Some(core) => r.waiting.get(core).copied() == Some(true),
                            None => r.iommu,
                        }
                });
                if !Self::is_mapped(&self.caps, t) && !known {
                    return Err(JoinBroken::StaleEntry);
                }
                if t.access == Access::Write && self.caps.is_sealed(t.frame) {
                    return Err(JoinBroken::SealedWritable);
                }
                // Writable here, executable anywhere else; or the reverse.
                let other = match t.access {
                    Access::Write => Access::Exec,
                    Access::Exec => Access::Write,
                    Access::Read => continue,
                };
                let same = |o: &Translation| {
                    o.frame == t.frame && o.frame_born == t.frame_born && o.access == other
                };
                let in_a_tlb = self.tlbs.iter().flatten().flatten().any(same)
                    || self.iotlb.iter().flatten().any(same);
                let in_a_table = Self::recorded(&self.caps).any(|(_, o, _)| same(&o));
                if in_a_tlb || in_a_table {
                    return Err(JoinBroken::WritableAndExecutable);
                }
            }
        }
        Ok(())
    }
}
