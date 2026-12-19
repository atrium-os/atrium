//! Several cores, one kernel lock, and the time a removed mapping lingers
//! in a TLB (kernel spec §5.5; review findings H4 and C1-9).
//!
//! The capability model treats `unmap` as instant. On a machine with more
//! than one core it is not: another core may hold the translation in its
//! TLB and go on using it until it has been told to forget it. This model
//! is about exactly that window and about the lock, and about nothing
//! else. It has no capabilities and no rights; a mapping is an entry in a
//! table. Its rules are the ones the kernel must follow:
//!
//! - **Nobody waits while holding the lock.** A call takes the lock, does
//!   a bounded amount of work, and gives the lock back. If it has to wait
//!   for other cores, it waits without the lock.
//! - **A core that waits in the kernel serves invalidation requests.**
//!   Interrupts are masked in the kernel, so a core that spins for the
//!   lock, or waits for other cores, would never see the request that some
//!   other waiting core needs it to answer. It polls instead.
//! - **A mapping counts until every core has forgotten it.** `unmap`
//!   takes the mapping out of the table at once, so no TLB can load it
//!   again, and leaves a *pending invalidation* that names the cores still
//!   to answer. Until the last one has, the frame is still written (or
//!   run) for the purposes of `seal`, of a writable or executable `map`,
//!   and of reusing the memory. A call that meets a pending invalidation
//!   waits for it, without the lock, and tries again, once; if another is
//!   in the way then, it returns "busy" and its caller decides.
//! - **Each core has its own invalidation record**, which it alone makes
//!   (under the lock) and retires. The others only clear their flag in it.
//!   So seeing that everyone has answered and retiring the record can be
//!   two operations with anything in between, and a waiter can tell the
//!   invalidation it waits for from a later one by the same core.
//! - **`unmap` returns when the mapping is gone everywhere.** The caller
//!   waits, without the lock, for every core to answer. So after `unmap`
//!   returns, nothing can reach the frame through that mapping; the
//!   memory manager relies on this to take memory back from a cell.
//!
//! [`Policy`] can switch each rule off. That is for the tests, which show
//! that the model without a rule deadlocks or lets a sealed frame be
//! written: a model that could not fail would show nothing.
//!
//! What is left out: which cores actually need to be told (every other
//! core is told, always; telling fewer is an optimisation with its own
//! proof to do), address-space switches (a core stays in one address
//! space), IOMMU invalidation (same shape, one more party that must
//! answer), fairness of the lock, and the live-update rendezvous.

use crate::state::Access;

/// A kernel call, made by a core on the address space it runs in.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Call {
    /// Map a frame with the access given.
    Map {
        /// The frame.
        frame: usize,
        /// The access.
        access: Access,
    },
    /// Remove the mapping of a frame.
    Unmap {
        /// The frame.
        frame: usize,
    },
    /// Seal a frame.
    Seal {
        /// The frame.
        frame: usize,
    },
    /// Remove every mapping of the address space at once: what a revoke,
    /// the deletion of a CNode or a batched unmap does. One invalidation
    /// covers them all (review finding C12-2).
    UnmapAll,
}

impl Call {
    const fn frame(self) -> usize {
        match self {
            Call::Map { frame, .. } | Call::Unmap { frame } | Call::Seal { frame } => frame,
            // Names no single frame; `run` never asks.
            Call::UnmapAll => usize::MAX,
        }
    }
}

/// What a core is doing.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Mode<const C: usize> {
    /// Running user code, interrupts on.
    User,
    /// In the kernel, waiting for the lock.
    Spin(Call),
    /// In the kernel with the lock, about to do the call.
    Holding(Call),
    /// In the kernel, waiting for the lock to try the call a second and
    /// last time.
    Respin(Call),
    /// In the kernel with the lock, about to try the call the second
    /// time. If a pending invalidation is in the way again, the call
    /// returns [`Outcome::Busy`] instead of waiting again: a core never
    /// goes round in the kernel at the pace of other cores' calls
    /// (review finding C12-1).
    Reholding(Call),
    /// In the kernel after `unmap` took the mapping out of the table,
    /// waiting for the other cores to forget it.
    WaitAcks,
    /// In the kernel after `unmap`, having seen that every core has
    /// answered and about to retire its record. Seeing and retiring are
    /// two steps, as they are two operations in the kernel, and anything
    /// may happen between them (review finding C11-1).
    Finishing,
    /// In the kernel without the lock, waiting for the pending
    /// invalidations that the call ran into; the call is tried again
    /// afterwards.
    WaitFrame {
        /// The call to try again.
        call: Call,
        /// The cores whose invalidation, the one pending when the call
        /// ran, is waited for. A later invalidation by the same core is
        /// not: the kernel tells them apart by a sequence number in the
        /// record, and the model by taking the core out of this set when
        /// it starts a new one (review finding C11-2).
        on: [bool; C],
    },
}

/// The rules, each of which can be switched off to show what it is for.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Policy {
    /// `unmap` keeps the lock while it waits for the other cores.
    pub holder_waits: bool,
    /// A core waiting for the lock serves invalidation requests.
    pub poll_while_spinning: bool,
    /// A core waiting for other cores, or for a pending invalidation,
    /// serves invalidation requests.
    pub poll_while_waiting: bool,
    /// `unmap` tells the other cores at all, and the mapping counts until
    /// they have answered.
    pub shoot_down: bool,
}

impl Policy {
    /// The rules of the kernel spec.
    pub const SPEC: Policy = Policy {
        holder_waits: false,
        poll_while_spinning: true,
        poll_while_waiting: true,
        shoot_down: true,
    };
}

/// One thing that happens. Steps of different cores interleave freely.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Step {
    /// A core in user mode makes a kernel call.
    Enter {
        /// The core.
        core: usize,
        /// The call.
        call: Call,
    },
    /// A core in user mode touches a frame. On a TLB miss the hardware
    /// reads the table, without any lock.
    Touch {
        /// The core.
        core: usize,
        /// The frame.
        frame: usize,
        /// Read, write or execute.
        access: Access,
    },
    /// A core waiting for the lock gets it.
    Acquire {
        /// The core.
        core: usize,
    },
    /// The core holding the lock does its call.
    Run {
        /// The core.
        core: usize,
    },
    /// A core in user mode takes the invalidation interrupt.
    Interrupt {
        /// The core.
        core: usize,
    },
    /// A core waiting in the kernel serves its invalidation requests.
    Poll {
        /// The core.
        core: usize,
    },
    /// A core that was waiting for other cores goes on: back to user mode
    /// after `unmap`, or back to the lock to try its call again.
    Resume {
        /// The core.
        core: usize,
    },
}

/// Why a call was refused.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Refusal {
    /// No such frame.
    BadFrame,
    /// The frame is already mapped in this address space.
    AlreadyMapped,
    /// The frame is not mapped in this address space.
    NotMapped,
    /// The frame is sealed.
    Sealed,
    /// A mapping in the table rules this out: the frame is written, or
    /// run, somewhere.
    Conflict,
}

/// What a step did.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Outcome {
    /// The step happened; nothing more to say.
    Stepped,
    /// The call is complete and the core is back in user mode.
    Done,
    /// The call was refused and the core is back in user mode.
    Refused(Refusal),
    /// The call met a pending invalidation; the core waits for it without
    /// the lock and will try again.
    Again,
    /// The call met a pending invalidation for the second time and is
    /// back in user mode, nothing done; the caller may make it again.
    Busy,
    /// `unmap` took the mapping out of the table; the core now waits for
    /// the other cores.
    Waiting,
    /// The access is allowed (by the TLB, or loaded from the table).
    Allowed,
    /// The access faults.
    Fault,
}

/// Why a step could not happen.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum StepError {
    /// The step is not possible in this state.
    NotEnabled,
    /// The model itself is broken.
    Internal,
}

/// A broken invariant.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Broken {
    /// A TLB holds a translation that is neither in the table nor covered
    /// by a pending invalidation naming that core: memory can be reached
    /// that the kernel believes unreachable.
    StaleEntry,
    /// A sealed frame is writable somewhere, in the table or in a TLB.
    SealedWritable,
    /// A frame is writable in one place and executable in another, at
    /// least one of them a TLB.
    WritableAndExecutable,
    /// A core's requests and the pending invalidations disagree.
    Requests,
    /// The lock and the cores' modes disagree.
    Lock,
    /// The tables themselves are malformed.
    Malformed,
}

/// A mapping removed from the table that some cores may still hold. Each
/// core has one record, for the one `unmap` it can be doing: it alone
/// makes it (under the lock) and retires it, and the other cores only
/// clear their own flag in it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Pending<const C: usize, const F: usize> {
    space: usize,
    /// The mappings removed, by frame: one record covers a whole batch,
    /// so that removing many mappings costs one round of requests and not
    /// one each. The kernel's record is bounded the same way: a fixed
    /// number of entries, and a batch that is full is sent before the
    /// next mapping is removed.
    removed: [Option<Access>; F],
    /// The cores that have not answered yet.
    waiting: [bool; C],
}

impl<const C: usize, const F: usize> Pending<C, F> {
    fn of(&self, frame: usize) -> Option<Access> {
        self.removed.get(frame).copied().flatten()
    }

    fn active(&self) -> bool {
        self.waiting.iter().any(|w| *w)
    }

    fn outstanding(&self) -> usize {
        self.waiting.iter().filter(|w| **w).count()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Core<const C: usize, const F: usize> {
    mode: Mode<C>,
    /// The translations this core holds, for its own address space.
    tlb: [Option<Access>; F],
    /// Invalidation requests not yet served, by the core that asked.
    inbox: [bool; C],
}

/// `C` cores, `S` address spaces, `F` frames. Core `c` runs in address
/// space `c % S`, for good.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Machine<const C: usize, const S: usize, const F: usize> {
    policy: Policy,
    lock: Option<usize>,
    cores: [Core<C, F>; C],
    /// The page tables: what each address space maps.
    table: [[Option<Access>; F]; S],
    /// Each core's record.
    pending: [Option<Pending<C, F>>; C],
    sealed: [bool; F],
}

fn permits(held: Option<Access>, wanted: Access) -> bool {
    match (held, wanted) {
        (Some(Access::Read | Access::Write | Access::Exec), Access::Read)
        | (Some(Access::Write), Access::Write)
        | (Some(Access::Exec), Access::Exec) => true,
        (_, _) => false,
    }
}

impl<const C: usize, const S: usize, const F: usize> Machine<C, S, F> {
    /// Every core in user mode, nothing mapped.
    #[must_use]
    pub const fn new(policy: Policy) -> Self {
        Self {
            policy,
            lock: None,
            cores: [Core {
                mode: Mode::User,
                tlb: [None; F],
                inbox: [false; C],
            }; C],
            table: [[None; F]; S],
            pending: [None; C],
            sealed: [false; F],
        }
    }

    /// The address space a core runs in.
    #[must_use]
    pub fn space_of(core: usize) -> Option<usize> {
        if core < C {
            core.checked_rem(S)
        } else {
            None
        }
    }

    /// What a core is doing.
    #[must_use]
    pub fn mode(&self, core: usize) -> Option<Mode<C>> {
        self.cores.get(core).map(|c| c.mode)
    }

    /// Whether the frame is sealed.
    #[must_use]
    pub fn is_sealed(&self, frame: usize) -> bool {
        self.sealed.get(frame).copied().unwrap_or(false)
    }

    /// What the table maps for a frame in an address space.
    #[must_use]
    pub fn mapped(&self, space: usize, frame: usize) -> Option<Access> {
        self.table
            .get(space)
            .and_then(|row| row.get(frame))
            .copied()
            .flatten()
    }

    /// What a core's TLB holds for a frame.
    #[must_use]
    pub fn cached(&self, core: usize, frame: usize) -> Option<Access> {
        self.cores
            .get(core)
            .and_then(|c| c.tlb.get(frame))
            .copied()
            .flatten()
    }

    /// Whether nothing is in progress: every core in user mode, the lock
    /// free, no request unserved, no invalidation pending.
    #[must_use]
    pub fn is_quiescent(&self) -> bool {
        self.lock.is_none()
            && self
                .cores
                .iter()
                .all(|c| c.mode == Mode::User && c.inbox.iter().all(|b| !*b))
            && self.pending.iter().all(Option::is_none)
    }

    /// Whether the frame could be given back as free memory now: mapped
    /// nowhere and no invalidation of it pending. The invariants then say
    /// no TLB holds it.
    #[must_use]
    pub fn reusable(&self, frame: usize) -> bool {
        self.in_table(frame, |_| true) == Some(false)
            && !self.blockers(|p| p.of(frame).is_some()).iter().any(|b| *b)
    }

    /// How many answers from other cores a waiting core still waits for;
    /// 0 for a core that is not waiting, or that can go on.
    #[must_use]
    pub fn awaited(&self, core: usize) -> usize {
        let of = |unmapper: usize| {
            self.pending
                .get(unmapper)
                .and_then(Option::as_ref)
                .map_or(0, Pending::outstanding)
        };
        match self.mode(core) {
            Some(Mode::WaitAcks) => of(core),
            Some(Mode::WaitFrame { on, .. }) => on
                .iter()
                .enumerate()
                .filter(|(_, waited)| **waited)
                .map(|(unmapper, _)| of(unmapper))
                .fold(0, usize::saturating_add),
            _ => 0,
        }
    }

    fn core(&self, core: usize) -> Result<&Core<C, F>, StepError> {
        self.cores.get(core).ok_or(StepError::NotEnabled)
    }

    fn core_mut(&mut self, core: usize) -> Result<&mut Core<C, F>, StepError> {
        self.cores.get_mut(core).ok_or(StepError::NotEnabled)
    }

    /// Whether any address space maps `frame` with an access `f` accepts.
    /// `None` for a frame that does not exist.
    fn in_table(&self, frame: usize, f: impl Fn(Access) -> bool) -> Option<bool> {
        let mut any = false;
        for row in &self.table {
            if let Some(a) = row.get(frame)? {
                any |= f(*a);
            }
        }
        Some(any)
    }

    /// The cores whose record is still waiting for some core and matches.
    fn blockers(&self, matches: impl Fn(&Pending<C, F>) -> bool) -> [bool; C] {
        let mut on = [false; C];
        for (flag, record) in on.iter_mut().zip(self.pending.iter()) {
            *flag = record.as_ref().is_some_and(|p| p.active() && matches(p));
        }
        on
    }

    fn has_requests(&self, core: usize) -> bool {
        self.cores
            .get(core)
            .is_some_and(|c| c.inbox.iter().any(|b| *b))
    }

    /// Take one step.
    ///
    /// # Errors
    /// `NotEnabled` if the step cannot happen in this state (nothing has
    /// changed then), `Internal` if the model is broken.
    pub fn step(&mut self, step: Step) -> Result<Outcome, StepError> {
        match step {
            Step::Enter { core, call } => {
                let c = self.core_mut(core)?;
                if c.mode != Mode::User {
                    return Err(StepError::NotEnabled);
                }
                c.mode = Mode::Spin(call);
                Ok(Outcome::Stepped)
            }
            Step::Touch {
                core,
                frame,
                access,
            } => self.touch(core, frame, access),
            Step::Acquire { core } => {
                let next = match self.core(core)?.mode {
                    Mode::Spin(call) => Mode::Holding(call),
                    Mode::Respin(call) => Mode::Reholding(call),
                    _ => return Err(StepError::NotEnabled),
                };
                if self.lock.is_some() {
                    return Err(StepError::NotEnabled);
                }
                self.lock = Some(core);
                self.core_mut(core)?.mode = next;
                Ok(Outcome::Stepped)
            }
            Step::Run { core } => {
                let (Mode::Holding(call) | Mode::Reholding(call)) = self.core(core)?.mode else {
                    return Err(StepError::NotEnabled);
                };
                if self.lock != Some(core) {
                    return Err(StepError::Internal);
                }
                self.run(core, call)
            }
            Step::Interrupt { core } => {
                if self.core(core)?.mode != Mode::User {
                    return Err(StepError::NotEnabled);
                }
                self.serve(core)
            }
            Step::Poll { core } => {
                let allowed = match self.core(core)?.mode {
                    Mode::Spin(_) | Mode::Respin(_) => self.policy.poll_while_spinning,
                    Mode::WaitAcks | Mode::Finishing | Mode::WaitFrame { .. } => {
                        self.policy.poll_while_waiting
                    }
                    // The lock holder runs to the end of its call, and
                    // user mode takes the interrupt instead.
                    Mode::Holding(_) | Mode::Reholding(_) | Mode::User => false,
                };
                if !allowed {
                    return Err(StepError::NotEnabled);
                }
                self.serve(core)
            }
            Step::Resume { core } => self.resume(core),
        }
    }

    fn touch(&mut self, core: usize, frame: usize, access: Access) -> Result<Outcome, StepError> {
        let space = Self::space_of(core).ok_or(StepError::NotEnabled)?;
        if self.core(core)?.mode != Mode::User {
            return Err(StepError::NotEnabled);
        }
        let held = *self
            .core(core)?
            .tlb
            .get(frame)
            .ok_or(StepError::NotEnabled)?;
        if permits(held, access) {
            return Ok(Outcome::Allowed);
        }
        // A miss: the hardware reads the table, asking no one.
        let entry = self.mapped(space, frame);
        if !permits(entry, access) {
            return Ok(Outcome::Fault);
        }
        *self
            .core_mut(core)?
            .tlb
            .get_mut(frame)
            .ok_or(StepError::Internal)? = entry;
        Ok(Outcome::Allowed)
    }

    /// Serve every invalidation request the core has: forget the
    /// translation and say so.
    fn serve(&mut self, core: usize) -> Result<Outcome, StepError> {
        if !self.has_requests(core) {
            return Err(StepError::NotEnabled);
        }
        let own = Self::space_of(core).ok_or(StepError::Internal)?;
        let c = self.cores.get_mut(core).ok_or(StepError::Internal)?;
        for (request, record) in c.inbox.iter_mut().zip(self.pending.iter_mut()) {
            if !*request {
                continue;
            }
            *request = false;
            let p = record.as_mut().ok_or(StepError::Internal)?;
            if p.space == own {
                for (held, removed) in c.tlb.iter_mut().zip(p.removed.iter()) {
                    if removed.is_some() {
                        *held = None;
                    }
                }
            }
            *p.waiting.get_mut(core).ok_or(StepError::Internal)? = false;
        }
        Ok(Outcome::Stepped)
    }

    fn resume(&mut self, core: usize) -> Result<Outcome, StepError> {
        let active = |m: &Self, unmapper: usize| {
            m.pending
                .get(unmapper)
                .and_then(Option::as_ref)
                .is_some_and(Pending::active)
        };
        match self.core(core)?.mode {
            Mode::WaitAcks => {
                if active(self, core) {
                    return Err(StepError::NotEnabled);
                }
                self.core_mut(core)?.mode = Mode::Finishing;
                Ok(Outcome::Stepped)
            }
            Mode::Finishing => {
                // Only this core makes or retires its record, so nothing
                // can have put a new one here since it looked.
                *self.pending.get_mut(core).ok_or(StepError::Internal)? = None;
                if self.lock == Some(core) {
                    self.lock = None;
                }
                self.core_mut(core)?.mode = Mode::User;
                Ok(Outcome::Done)
            }
            Mode::WaitFrame { call, on } => {
                if on
                    .iter()
                    .enumerate()
                    .any(|(unmapper, waited)| *waited && active(self, unmapper))
                {
                    return Err(StepError::NotEnabled);
                }
                self.core_mut(core)?.mode = Mode::Respin(call);
                Ok(Outcome::Stepped)
            }
            Mode::User
            | Mode::Spin(_)
            | Mode::Holding(_)
            | Mode::Respin(_)
            | Mode::Reholding(_) => Err(StepError::NotEnabled),
        }
    }

    /// Leave the kernel: give the lock back and return to user mode.
    fn leave(&mut self, core: usize, outcome: Outcome) -> Result<Outcome, StepError> {
        self.lock = None;
        self.core_mut(core)?.mode = Mode::User;
        Ok(outcome)
    }

    /// Give the lock back and wait, outside it, for the pending
    /// invalidations that are in the way, and for no others; the call is
    /// tried again afterwards.
    fn again(
        &mut self,
        core: usize,
        call: Call,
        in_the_way: impl Fn(&Pending<C, F>) -> bool,
    ) -> Result<Outcome, StepError> {
        let on = self.blockers(in_the_way);
        if !on.iter().any(|b| *b) {
            return Err(StepError::Internal);
        }
        // Wait in the kernel once. The second time, hand the decision
        // back to the caller.
        if matches!(self.core(core)?.mode, Mode::Reholding(_)) {
            return self.leave(core, Outcome::Busy);
        }
        self.lock = None;
        self.core_mut(core)?.mode = Mode::WaitFrame { call, on };
        Ok(Outcome::Again)
    }

    fn run(&mut self, core: usize, call: Call) -> Result<Outcome, StepError> {
        let space = Self::space_of(core).ok_or(StepError::Internal)?;
        let frame = call.frame();
        let refuse = |r| Outcome::Refused(r);
        if call == Call::UnmapAll {
            return self.unmap(core, space, [true; F]);
        }
        if frame >= F {
            return self.leave(core, refuse(Refusal::BadFrame));
        }
        let writes = |a| a == Access::Write;
        let runs = |a| a == Access::Exec;
        // `None` cannot happen below: the frame exists.
        let table_writes = self.in_table(frame, writes).ok_or(StepError::Internal)?;
        let table_runs = self.in_table(frame, runs).ok_or(StepError::Internal)?;
        let old_writes = |p: &Pending<C, F>| p.of(frame) == Some(Access::Write);
        let old_runs = |p: &Pending<C, F>| p.of(frame) == Some(Access::Exec);
        let same_page = |p: &Pending<C, F>| p.of(frame).is_some() && p.space == space;
        let pending =
            |m: &Self, f: &dyn Fn(&Pending<C, F>) -> bool| m.blockers(f).iter().any(|b| *b);
        match call {
            Call::Map { access, .. } => {
                if self.mapped(space, frame).is_some() {
                    return self.leave(core, refuse(Refusal::AlreadyMapped));
                }
                // The old translation of this very page is still about.
                if pending(self, &same_page) {
                    return self.again(core, call, same_page);
                }
                match access {
                    Access::Read => {}
                    Access::Write => {
                        if self.is_sealed(frame) {
                            return self.leave(core, refuse(Refusal::Sealed));
                        }
                        if table_runs {
                            return self.leave(core, refuse(Refusal::Conflict));
                        }
                        if pending(self, &old_runs) {
                            return self.again(core, call, old_runs);
                        }
                    }
                    Access::Exec => {
                        if table_writes {
                            return self.leave(core, refuse(Refusal::Conflict));
                        }
                        if pending(self, &old_writes) {
                            return self.again(core, call, old_writes);
                        }
                    }
                }
                *self
                    .table
                    .get_mut(space)
                    .and_then(|row| row.get_mut(frame))
                    .ok_or(StepError::Internal)? = Some(access);
                self.leave(core, Outcome::Done)
            }
            Call::Seal { .. } => {
                if self.is_sealed(frame) {
                    return self.leave(core, Outcome::Done);
                }
                if table_writes {
                    return self.leave(core, refuse(Refusal::Conflict));
                }
                if pending(self, &old_writes) {
                    return self.again(core, call, old_writes);
                }
                *self.sealed.get_mut(frame).ok_or(StepError::Internal)? = true;
                self.leave(core, Outcome::Done)
            }
            Call::Unmap { .. } => {
                let mut which = [false; F];
                *which.get_mut(frame).ok_or(StepError::Internal)? = true;
                self.unmap(core, space, which)
            }
            // Handled above.
            Call::UnmapAll => Err(StepError::Internal),
        }
    }

    /// Remove the mappings of the frames chosen from the address space's
    /// table, under the lock, and leave one invalidation for all of them.
    fn unmap(&mut self, core: usize, space: usize, which: [bool; F]) -> Result<Outcome, StepError> {
        let mut removed = [None; F];
        let row = self.table.get_mut(space).ok_or(StepError::Internal)?;
        let own = self.cores.get_mut(core).ok_or(StepError::Internal)?;
        for (((entry, chosen), gone), held) in row
            .iter_mut()
            .zip(which.iter())
            .zip(removed.iter_mut())
            .zip(own.tlb.iter_mut())
        {
            if *chosen && entry.is_some() {
                // Out of the table first: from here on no TLB can load it.
                *gone = entry.take();
                *held = None;
            }
        }
        if removed.iter().all(Option::is_none) {
            return self.leave(core, Outcome::Refused(Refusal::NotMapped));
        }
        if !self.policy.shoot_down {
            return self.leave(core, Outcome::Done);
        }
        let mut waiting = [false; C];
        for (other, (c, w)) in self.cores.iter_mut().zip(waiting.iter_mut()).enumerate() {
            // Whoever waits for this core's previous invalidation does not
            // wait for this one.
            if let Mode::WaitFrame { on, .. } = &mut c.mode {
                *on.get_mut(core).ok_or(StepError::Internal)? = false;
            }
            if other == core {
                continue;
            }
            *w = true;
            *c.inbox.get_mut(core).ok_or(StepError::Internal)? = true;
        }
        let record = self.pending.get_mut(core).ok_or(StepError::Internal)?;
        if record.is_some() {
            return Err(StepError::Internal);
        }
        *record = Some(Pending {
            space,
            removed,
            waiting,
        });
        if !self.policy.holder_waits {
            self.lock = None;
        }
        self.core_mut(core)?.mode = Mode::WaitAcks;
        Ok(Outcome::Waiting)
    }

    /// Check every invariant.
    ///
    /// # Errors
    /// The first broken invariant found.
    pub fn check(&self) -> Result<(), Broken> {
        // The lock is held exactly by a core that is doing a call (or, if
        // the policy says so, waiting with it).
        for (i, c) in self.cores.iter().enumerate() {
            let holds = self.lock == Some(i);
            let may = match c.mode {
                Mode::Holding(_) | Mode::Reholding(_) => Some(true),
                Mode::WaitAcks | Mode::Finishing => Some(self.policy.holder_waits),
                Mode::User | Mode::Spin(_) | Mode::Respin(_) | Mode::WaitFrame { .. } => {
                    Some(false)
                }
            };
            if may != Some(holds) {
                return Err(Broken::Lock);
            }
        }
        if self.lock.is_some_and(|l| l >= C) {
            return Err(Broken::Lock);
        }
        for (i, c) in self.cores.iter().enumerate() {
            let own = Self::space_of(i).ok_or(Broken::Malformed)?;
            // A request is unserved exactly when the asking core's record
            // still waits for this core.
            for (request, record) in c.inbox.iter().zip(self.pending.iter()) {
                let waits = record
                    .as_ref()
                    .and_then(|p| p.waiting.get(i))
                    .copied()
                    .unwrap_or(false);
                if waits != *request {
                    return Err(Broken::Requests);
                }
            }
            for (frame, held) in c.tlb.iter().enumerate() {
                let Some(held) = *held else { continue };
                // Every translation a core holds is in the table, or the
                // kernel knows this core has yet to forget it.
                let in_table = self.mapped(own, frame) == Some(held);
                let known = self.pending.iter().flatten().any(|p| {
                    p.space == own
                        && p.of(frame) == Some(held)
                        && p.waiting.get(i).copied().unwrap_or(false)
                });
                if !in_table && !known {
                    return Err(Broken::StaleEntry);
                }
            }
        }
        // A core has a record exactly while it is finishing an unmap, and
        // a record names a real page.
        for (c, record) in self.cores.iter().zip(self.pending.iter()) {
            let unmapping = matches!(c.mode, Mode::WaitAcks | Mode::Finishing);
            if record.is_some() != unmapping
                || record.is_some_and(|p| p.space >= S || p.removed.iter().all(Option::is_none))
                || (c.mode == Mode::Finishing && record.is_some_and(|p| p.active()))
            {
                return Err(Broken::Requests);
            }
        }
        for frame in 0..F {
            let cached = |wanted: Access| {
                self.cores
                    .iter()
                    .any(|c| c.tlb.get(frame).copied().flatten() == Some(wanted))
            };
            let table = |wanted: Access| self.in_table(frame, |a| a == wanted).unwrap_or(false);
            let writable = cached(Access::Write) || table(Access::Write);
            let runnable = cached(Access::Exec) || table(Access::Exec);
            if self.is_sealed(frame) && writable {
                return Err(Broken::SealedWritable);
            }
            if writable && runnable {
                return Err(Broken::WritableAndExecutable);
            }
        }
        Ok(())
    }
}
