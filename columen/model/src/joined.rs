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
//! - **A call that would remove mappings removes them first, and nothing
//!   else.** They come out under the lock, a record naming them goes to
//!   the other cores, and the caller waits for the answers. The rest of
//!   the call (deleting the capability, destroying the object, freeing
//!   its memory) has not happened: `Unmap` is then complete, and every
//!   other call returns "preempted" and is made again. It is done a
//!   record's worth at a time, so a revoke that removes many mappings
//!   costs one round of requests for each batch.
//! - **A frame object is not destroyed while a record names it.** The
//!   call that would destroy it returns "preempted". So memory is never
//!   handed out again while a core can still reach it.
//! - **`Seal` and a writable or executable `Map` return "busy" while a
//!   record names a mapping of the frame that would have ruled them
//!   out.**
//! - **Destroying an address space is one record for the whole space**,
//!   and a mapping into a destroyed address space is not let go of while
//!   that record is unanswered.
//!
//! One locked section is one step here. How the lock is taken and how a
//! core waits is [`Machine`](crate::Machine)'s subject and is not
//! repeated. Also left out: addresses (a mapping is a frame in an address
//! space, so two mappings of one frame in one space with the same access
//! look alike), translation tables as installed objects, the IOMMU as a
//! party (device mappings are instant here), and which address space a
//! core runs in (a core may load any live mapping).

use crate::state::{Access, Error, Kind, ObjId, Progress, Rights, SlotRef, State};

/// Translations a core can hold.
const TLB: usize = 2;
/// Mappings one invalidation record can name.
const BATCH: usize = 2;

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
    /// `Delete`, with a budget large enough to finish.
    Delete { slot: SlotRef },
    /// `Revoke`, with a budget large enough to finish.
    Revoke { slot: SlotRef },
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
    /// A core serves the invalidation requests it has.
    Serve {
        /// The core.
        core: usize,
    },
    /// A core that was waiting for answers has them all, retires its
    /// record and returns to user mode.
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
    /// A frame object named by a record is not destroyed.
    pub destroy_waits: bool,
    /// A mapping into a destroyed address space is not let go of while
    /// that address space's record is unanswered.
    pub dead_waits: bool,
}

impl JoinRules {
    /// The rules of the kernel spec.
    pub const SPEC: JoinRules = JoinRules {
        shoot_down: true,
        linger_blocks: true,
        destroy_waits: true,
        dead_waits: true,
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
}

impl<const O: usize, const K: usize> Record<O, K> {
    fn active(&self) -> bool {
        self.waiting.iter().any(|w| *w)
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
    /// address space it names still exists. `None` for an empty slot, a
    /// capability without a mapping, and device mappings.
    fn translation(caps: &State<O, CN>, slot: SlotRef) -> Option<(Translation, bool)> {
        let (m, frame) = caps.recorded_mapping(slot)?;
        if m.dma {
            return None;
        }
        let frame_born = caps.objs.get(usize::from(frame.0))?.born;
        Some((
            Translation {
                frame,
                frame_born,
                space: m.space,
                space_born: m.space_born,
                access: m.access,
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
            KernelCall::Delete { slot } => caps.delete(slot, u32::MAX),
            KernelCall::Revoke { slot } => caps.revoke(slot, u32::MAX),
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
                let tlb = self.tlbs.get_mut(core).ok_or(JoinError::Internal)?;
                if tlb.iter().flatten().any(|held| *held == t) {
                    return Ok(JoinOutcome::Loaded);
                }
                // Into a free place, or over the oldest.
                tlb.rotate_left(1);
                *tlb.last_mut().ok_or(JoinError::Internal)? = Some(t);
                Ok(JoinOutcome::Loaded)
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
                let record = self.records.get_mut(core).ok_or(JoinError::NotEnabled)?;
                match record {
                    Some(r) if !r.active() => {
                        *record = None;
                        Ok(JoinOutcome::Stepped)
                    }
                    _ => Err(JoinError::NotEnabled),
                }
            }
        }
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
        let mut after = self.caps.clone();
        let progress = match Self::apply(&mut after, call) {
            Ok(p) => p,
            Err(e) => return Ok(JoinOutcome::Refused(e)),
        };
        let held_back = if matches!(call, KernelCall::Unmap { .. }) {
            JoinOutcome::Busy
        } else {
            JoinOutcome::Preempted
        };
        // What the call would take away.
        let mut removed: [Option<(SlotRef, Translation)>; BATCH] = [None; BATCH];
        let mut more = false;
        let mut dead_in_the_way = false;
        for (slot, t, live) in Self::recorded(&self.caps) {
            let stays = Self::recorded(&after).any(|(_, other, _)| other == t);
            if stays {
                continue;
            }
            if live {
                match removed.iter_mut().find(|r| r.is_none()) {
                    Some(free) => *free = Some((slot, t)),
                    None => more = true,
                }
            } else if self.active().any(|r| r.names_space(t.space, t.space_born)) {
                dead_in_the_way = true;
            }
        }
        if self.rules.shoot_down && removed.iter().any(Option::is_some) {
            // Only the mappings go, a record's worth of them; the call
            // itself has not happened.
            let _ = more;
            let mut mappings = [None; BATCH];
            for ((slot, t), out) in removed.iter().flatten().zip(mappings.iter_mut()) {
                self.caps.unmap(*slot).map_err(|_| JoinError::Internal)?;
                *out = Some(*t);
            }
            return self.post(core, mappings, [None; O]);
        }
        if self.rules.dead_waits && dead_in_the_way {
            return Ok(held_back);
        }
        // Objects the call would destroy.
        let mut spaces = [None; O];
        let mut any_space = false;
        for (id, ((before, now), gone)) in self
            .caps
            .objs
            .iter()
            .zip(after.objs.iter())
            .zip(spaces.iter_mut())
            .enumerate()
        {
            let destroyed =
                before.kind.is_some() && (now.kind.is_none() || now.born != before.born);
            if !destroyed {
                continue;
            }
            match before.kind {
                Some(Kind::Frame) if self.rules.destroy_waits => {
                    let named = self.active().any(|r| {
                        r.mappings
                            .iter()
                            .flatten()
                            .any(|m| usize::from(m.frame.0) == id && m.frame_born == before.born)
                    });
                    if named {
                        return Ok(held_back);
                    }
                }
                Some(Kind::AddressSpace) => {
                    *gone = Some(before.born);
                    any_space = true;
                }
                _ => {}
            }
        }
        self.caps = after;
        if self.rules.shoot_down && any_space {
            return self.post(core, [None; BATCH], spaces);
        }
        Ok(match progress {
            Progress::Done => JoinOutcome::Done,
            Progress::Preempted => JoinOutcome::Preempted,
        })
    }

    /// Leave a record for the other cores, forget what it names on this
    /// core, and wait.
    fn post(
        &mut self,
        core: usize,
        mappings: [Option<Translation>; BATCH],
        spaces: [Option<u64>; O],
    ) -> Result<JoinOutcome, JoinError> {
        let mut waiting = [true; K];
        *waiting.get_mut(core).ok_or(JoinError::Internal)? = false;
        let record = Record {
            mappings,
            spaces,
            waiting,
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
        for (core, tlb) in self.tlbs.iter().enumerate() {
            for t in tlb.iter().flatten() {
                let frame = self.caps.objs.get(usize::from(t.frame.0));
                let alive =
                    frame.is_some_and(|o| o.kind == Some(Kind::Frame) && o.born == t.frame_born);
                if !alive {
                    return Err(JoinBroken::FreedFrame);
                }
                let known = self
                    .records
                    .iter()
                    .flatten()
                    .any(|r| r.covers(t) && r.waiting.get(core).copied() == Some(true));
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
                let in_a_tlb = self.tlbs.iter().flatten().flatten().any(|o| {
                    o.frame == t.frame && o.frame_born == t.frame_born && o.access == other
                });
                let in_a_table = Self::recorded(&self.caps).any(|(_, o, _)| {
                    o.frame == t.frame && o.frame_born == t.frame_born && o.access == other
                });
                if in_a_tlb || in_a_table {
                    return Err(JoinBroken::WritableAndExecutable);
                }
            }
        }
        Ok(())
    }
}
