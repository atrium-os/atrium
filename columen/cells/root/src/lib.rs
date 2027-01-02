//! The root task (design: `docs/spec/columen-cells.md` §4): the
//! first program, and the root of authority. It takes what the
//! kernel hands it, keeps the ledger of what it gave to whom, and is
//! told of the faults of every thread it started.
//!
//! The program is `src/main.rs`; what it is made of is here, where a
//! host can test it.
#![no_std]
#[cfg(test)]
extern crate std;

#[cfg(test)]
mod device_tests;
pub mod devices;
#[cfg(feature = "test-kernel")]
pub mod free;
pub mod grants;
#[cfg(feature = "test-kernel")]
mod lanes;
pub mod loader;
#[cfg(feature = "loads")]
pub mod loads;
#[cfg(feature = "test-kernel")]
pub mod measure;
pub mod memory;
pub mod scheduler;
#[cfg(feature = "test-kernel")]
pub mod second;
pub mod starting;
pub mod supervisor;
#[cfg(test)]
mod tests;
#[cfg(feature = "test-kernel")]
pub mod tour;
#[cfg(feature = "test-kernel")]
mod trial;

use columen_abi::boot::{Info, Processor, What};
use columen_abi::FOREVER;
use columen_rt::arch::own::{counter, Seed};
use columen_rt::cap::{
    CNode, Cap, Endpoint, ExecGrant, Frame, IoPorts, IommuControl, IrqControl, Kernel, Reply,
    Sched, Space as SpaceKind, Thread,
};
use columen_rt::clock::Clock;
use columen_rt::ipc::{self, HandedOver, Heard, Incoming, Message, Nobody, Report};
use columen_rt::memory::{Space, Untypeds, BUSY_TRIES, MOST_BLOCKS};
use columen_rt::slots::Slots;
use columen_rt::start::{own_buffer, Boot};
use columen_rt::window::Window;
use columen_rt::{again, Error, Gate};
use columen_supervisor::calls::{BOX_DONE, BOX_REFUSED, GIVE_BOX, TAKE_BOX};
use devices::DeviceBox;
use grants::{Grants, GRANT_SLOT_BITS};
use loader::LOADER;
use memory::MANAGER;
use scheduler::{Control, SCHEDULER};
use supervisor::{Supervisor, SUPERVISOR};

// Another crate of a build must not turn the test kernel's trap on
// unseen: what the runtime was built for is what this was built for.
const _: () = assert!(columen_rt::TEST_KERNEL == cfg!(feature = "test-kernel"));

/// Where the root task maps its message buffer: above everything the
/// kernel maps for it (`columen_kernel::first` ends below), which the
/// kernel would refuse to map over.
pub const BUFFER_AT: u64 = 0x5000_0000;

/// Where it writes frames that are for others, one at a time.
pub const WINDOW_AT: u64 = 0x5001_0000;

/// What the root task keeps of the machine's memory: the smallest
/// block of at least so many bytes, as a power of two, and all that
/// are smaller. Its own objects and the cells it starts come out of
/// it; the rest is the memory manager's.
pub const KEPT_BITS: u8 = 24;

/// The most cells the root task looks after. It starts the few
/// everything else is started by, not every cell of a system.
pub const MOST_CELLS: usize = 16;

/// How long the loader has to say where the device box goes, in
/// nanoseconds.
const OPEN_WITHIN: u64 = 500_000_000;

/// The label of the answer to a call the root task does not serve.
pub const NOT_SERVED: u16 = 0xffff;

/// A cell the root task started.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cell {
    /// Its number: the badge its calls and its faults come with.
    pub number: u64,
    /// Its thread.
    pub thread: Cap<Thread>,
    /// The time it runs on.
    pub sched: Cap<Sched>,
    /// The slot, in the root task's own CNode, of the CNode with the
    /// capabilities to what the cell is made of. It is made from the
    /// cell's memory and ends with it.
    pub parts: u32,
    /// The slot, likewise, of the cell's own CNode: a CNode is
    /// written to only through a capability in the root CNode.
    pub cnode: u32,
    /// The fault it was stopped for.
    pub stopped: Option<Report>,
}

/// What the root task was woken for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event {
    /// A call, or a message that wants no answer. The next
    /// [`Root::next`] is to bring the answer.
    Called(Incoming),
    /// A cell's fault. It is stopped and has no time.
    Stopped(Report),
    /// A cell's fault, and why the cell could not be stopped. It has
    /// its time still, and its thread may run again once nothing holds
    /// it as a caller.
    NotStopped(Report, Error),
    /// A fault with a number no cell has.
    Stranger(Report),
}

/// The blocks of the machine's memory the root task does not keep.
/// Only the start of the memory manager, which takes the value, opens
/// it.
struct Rest(Untypeds<MOST_BLOCKS>);

/// The root task's own capabilities, as the kernel put them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Own {
    /// Its CNode, which every slot address begins at.
    pub root: Cap<CNode>,
    /// Its thread.
    pub thread: Cap<Thread>,
    /// The right to vouch for code.
    pub exec: Cap<ExecGrant>,
    /// The right to put devices behind domains.
    pub iommu: Cap<IommuControl>,
    /// The right to give interrupts.
    pub irq: Cap<IrqControl>,
    /// Every I/O port, on a machine that has any.
    pub ports: Option<Cap<IoPorts>>,
    /// The page its traps are made from, which it shares with every
    /// cell it starts.
    pub trap_page: Cap<Frame>,
    /// The core it runs on.
    pub core: u32,
}

/// The machine's cores, by the kernel's numbers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Cores {
    /// How many there are: at most 64, the most that are used here.
    pub count: u32,
    /// A bit for each that does not run.
    pub left: u64,
}

impl Cores {
    /// The ones the boot information names.
    fn of(info: &Info<'_>) -> Cores {
        let mut cores = Cores { count: 0, left: 0 };
        for processor in info.entries::<Processor>().take(64) {
            if processor.left != 0 {
                cores.left |= 1u64.checked_shl(cores.count).unwrap_or(0);
            }
            cores.count = cores.count.saturating_add(1);
        }
        cores
    }
}

/// The root task.
pub struct Root<'a, G: Gate> {
    /// The way into the kernel, with the message buffer. It stays the
    /// one [`Root::begin`] was given.
    pub(crate) k: Kernel<'a, G>,
    /// What the kernel gave it.
    pub own: Own,
    /// The slots of its CNode with nothing in them.
    pub slots: Slots,
    /// Its memory.
    pub memory: Untypeds<MOST_BLOCKS>,
    /// The machine's memory that is not its own, until the memory
    /// manager is started.
    rest: Option<Rest>,
    /// The right to give time, until the scheduler is started: from
    /// then on [`scheduler::Scheduler`] holds it, which can do nothing
    /// with it but start the scheduler again.
    pub(crate) control: Option<Control>,
    /// The cores the kernel has.
    pub(crate) cores: Cores,
    /// Its address space, likewise. Nothing is mapped at
    /// [`WINDOW_AT`] but by [`Root::start`].
    pub(crate) space: Space,
    /// What it gave.
    pub grants: Grants,
    /// Where every cell's faults and calls arrive.
    pub endpoint: Cap<Endpoint>,
    /// What an answer that hands something over is given with
    /// ([`ipc::hand_over`]), from the root task's own memory.
    nobody: Nobody,
    /// Who is being served.
    pub reply: Cap<Reply>,
    /// The words the kernel drew for it, for whoever comes to need
    /// them: nobody does yet.
    pub seed: Seed,
    /// The time, if the kernel knows the counter's rate.
    pub clock: Option<Clock<'static>>,
    /// How many times a grant that an answer did not hand over could
    /// not be taken back at once. Its row stays, and goes with the
    /// cell's others.
    pub unsettled: u32,
    /// What there is for devices.
    pub devices: DeviceBox,
    cells: [Option<Cell>; MOST_CELLS],
}

impl<'a, G: Gate> Root<'a, G> {
    /// Take over what the kernel handed the program: the random
    /// words, a message buffer, a CNode for grants, an endpoint for
    /// faults.
    ///
    /// # Errors
    /// `EmptySlot` if the boot information lacks something it always
    /// has, or gives no memory or no slots; the kernel's.
    ///
    /// # Safety
    /// `gate` makes every trap through the page of `boot`
    /// ([`Boot::gate`]) and leaves the answer as the kernel gave it.
    pub unsafe fn begin(mut boot: Boot, gate: &'a G) -> Result<Root<'a, G>, Error> {
        let lacking = Error::Kernel(columen_abi::Error::EmptySlot);
        let slot = |what| boot.slot(what).ok_or(lacking);
        let own = Own {
            root: Cap::at(slot(What::Root)?),
            thread: Cap::at(slot(What::Thread)?),
            exec: Cap::at(slot(What::ExecGrant)?),
            iommu: Cap::at(slot(What::IommuControl)?),
            irq: Cap::at(slot(What::IrqControl)?),
            ports: boot.slot(What::IoPorts).map(Cap::at),
            trap_page: Cap::at(slot(What::TrapPage)?),
            core: boot.info().header().boot_core,
        };
        let control = Cap::at(slot(What::SchedControl)?);
        let cores = Cores::of(boot.info());
        let space: Cap<SpaceKind> = Cap::at(slot(What::Space)?);
        let mut slots = Slots::of_boot(boot.info()).ok_or(lacking)?;
        let mut memory = Untypeds::of_boot(boot.info()).ok_or(lacking)?;
        // Before anything is made: a block with an object of the root
        // task's in it could not be somebody else's.
        let full = Error::Kernel(columen_abi::Error::NoMemory);
        let rest = memory.split(KEPT_BITS).ok_or(full)?;
        let mut space = Space::new(space);

        let k = Kernel::new(gate);
        let seed = boot.seed(&k)?;
        // SAFETY: by the contract the gate is the real one, and the
        // boot information names the program's own address space.
        let buffer =
            unsafe { own_buffer(&k, &memory, &mut slots, &mut space, own.thread, BUFFER_AT)? };
        let k = k.with(buffer);

        let (index, at) = slots.take().ok_or(Error::NoSlot)?;
        memory.make_at::<CNode, G>(&k, at, GRANT_SLOT_BITS)?;
        let grants = Grants::over(index).ok_or(Error::NoSlot)?;
        let endpoint = memory.make(&k, &mut slots, 0)?;
        let nobody = Nobody::make(&k, &memory, &mut slots)?;
        let reply = memory.make(&k, &mut slots, 0)?;
        let devices = {
            let (index, _) = slots.take().ok_or(Error::NoSlot)?;
            let (hand, _) = slots.take().ok_or(Error::NoSlot)?;
            // SAFETY: the gate and the address space are the real ones, as
            // above, and nothing else is ever mapped or used at
            // `WINDOW_AT`.
            let window = unsafe { Window::over(k, WINDOW_AT, &mut space, &memory, &mut slots) };
            let mut window = window.ok_or(Error::Kernel(columen_abi::Error::BadArgument))?;
            let of = (own.root, own.iommu, own.irq);
            let hz = boot.clock().and_then(|c| c.rate()).map_or(0, |r| r.hz);
            DeviceBox::pack(
                &k,
                of,
                (boot.info(), hz),
                (index, hand),
                (&memory, &mut window),
            )?
        };
        Ok(Root {
            k,
            own,
            slots,
            memory,
            rest: Some(Rest(rest)),
            control: Some(Control::of(control)),
            cores,
            space,
            grants,
            endpoint,
            nobody,
            reply,
            seed,
            clock: boot.clock(),
            unsettled: 0,
            devices,
            cells: [None; MOST_CELLS],
        })
    }

    /// Answer the last caller with `answer`, if there was one, and
    /// wait until the time counter reaches `deadline` for a call or a
    /// fault. A cell that faulted is stopped and its time taken off
    /// it before this returns: stop and say is all the policy there
    /// is here, and starting it again is the supervisor's.
    ///
    /// A capability the answer hands over is named by its grant's own
    /// slot. Where the caller did not take it, the grant is taken
    /// back here and its row goes: the ledger says what a cell has.
    ///
    /// # Errors
    /// The kernel's. The answer is not to be given again: it was
    /// taken, or its caller has gone.
    pub fn next(&mut self, answer: Option<&Message<'_>>, deadline: u64) -> Result<Event, Error> {
        let served = match answer {
            // Whether a capability was handed over has to be known
            // before anything else is heard.
            Some(answer) if !answer.caps.is_empty() => {
                let handed = ipc::hand_over(&self.k, self.reply, &self.nobody, answer, &mut 0);
                if handed != Ok(HandedOver::Whole)
                    && self.grants.not_given(&self.k, answer).is_err()
                {
                    self.unsettled = self.unsettled.saturating_add(1);
                }
                handed?;
                ipc::recv(&self.k, self.endpoint, self.reply, deadline)
            }
            Some(answer) => ipc::reply_recv(&self.k, self.reply, self.endpoint, answer, deadline)?,
            None => ipc::recv(&self.k, self.endpoint, self.reply, deadline),
        };
        match served.heard? {
            Heard::Message(message) => Ok(Event::Called(message)),
            Heard::Fault(report) => self.fault(report),
            // The root task's thread is bound to no notification.
            Heard::Notified(bits) => Err(Error::BadAnswer(bits)),
        }
    }

    /// Stop the cell that faulted.
    fn fault(&mut self, report: Report) -> Result<Event, Error> {
        let k = self.k;
        let Some(cell) = self
            .cells
            .iter_mut()
            .flatten()
            .find(|c| c.number == report.badge)
        else {
            return Ok(Event::Stranger(report));
        };
        if let Err(e) = stop(&k, cell) {
            return Ok(Event::NotStopped(report, e));
        }
        cell.stopped = Some(report);
        Ok(Event::Stopped(report))
    }

    /// Look after a cell from now on. Its number is one or more: a
    /// capability with no badge is nobody's.
    ///
    /// # Errors
    /// [`Error::NoSlot`] if there are as many as there can be, one
    /// has the number, or the number is nought.
    fn look_after(&mut self, cell: Cell) -> Result<(), Error> {
        if !self.room_for(cell.number) {
            return Err(Error::NoSlot);
        }
        let place = self
            .cells
            .iter_mut()
            .find(|c| c.is_none())
            .ok_or(Error::NoSlot)?;
        *place = Some(cell);
        Ok(())
    }

    /// Put time into a context, on the core the root task runs on.
    ///
    /// # Errors
    /// `NoRights` once the scheduler is started: time comes from there
    /// then. The kernel's.
    pub(crate) fn give_time(
        &self,
        sched: Cap<Sched>,
        (budget, period): (u64, u64),
    ) -> Result<(), Error> {
        self.give_time_on(sched, (budget, period), self.own.core)
    }

    /// The same on another core.
    pub(crate) fn give_time_on(
        &self,
        sched: Cap<Sched>,
        (budget, period): (u64, u64),
        core: u32,
    ) -> Result<(), Error> {
        let control = self
            .control
            .as_ref()
            .ok_or(Error::Kernel(columen_abi::Error::NoRights))?;
        control.configure(&self.k, sched, (budget, period), core)
    }

    /// Whether this core runs.
    pub(crate) fn runs(&self, core: u32) -> bool {
        core < self.cores.count && self.cores.left.checked_shr(core).unwrap_or(0) & 1 == 0
    }

    /// The core that is `after` running ones after the root task's own,
    /// round and round.
    pub(crate) fn core_after(&self, after: u32) -> u32 {
        let own = self.own.core;
        let count = self.cores.count;
        let place = |core: &u32| core.checked_sub(own).unwrap_or(core.saturating_add(count));
        let running = (0..count).filter(|core| self.runs(*core));
        let all = u32::try_from(running.clone().count()).unwrap_or(0);
        let nth = after.checked_rem(all).unwrap_or(0);
        // In the order from its own on: the one with `nth` before it.
        let before = |core: &u32| {
            let less = running.clone().filter(|c| place(c) < place(core));
            u32::try_from(less.count()).unwrap_or(u32::MAX)
        };
        running
            .clone()
            .find(|core| before(core) == nth)
            .unwrap_or(own)
    }

    /// Whether a cell with this number can be looked after.
    fn room_for(&self, number: u64) -> bool {
        number != 0 && self.cell(number).is_none() && self.cells.iter().any(Option::is_none)
    }

    /// The cell with this number.
    #[must_use]
    pub fn cell(&self, number: u64) -> Option<&Cell> {
        self.cells.iter().flatten().find(|c| c.number == number)
    }

    /// Take a cell down: it stops, everything it was given is taken
    /// back, and what it was made of goes with its memory. How many
    /// grants it had.
    ///
    /// # Errors
    /// `EmptySlot` if there is no such cell; the kernel's. The cell
    /// is looked after still, and this can be called again.
    pub fn take_down(&mut self, number: u64) -> Result<usize, Error> {
        let k = self.k;
        let place = self
            .cells
            .iter_mut()
            .find(|c| c.is_some_and(|c| c.number == number))
            .ok_or(Error::Kernel(columen_abi::Error::EmptySlot))?;
        if let Some(cell) = place.as_ref() {
            // A second try may find the cell's parts gone already.
            match stop(&k, cell) {
                Err(Error::Kernel(e)) if gone(e) => {}
                other => other?,
            }
        }
        let taken = self.grants.take_back(&k, number)?;
        if let Some(cell) = place.take() {
            self.slots.give_back(cell.parts);
            self.slots.give_back(cell.cnode);
        }
        Ok(taken)
    }

    /// Do what a cell asks for: the label of the answer. Only the
    /// supervisor asks for anything, which is where the device box is to be.
    fn called(&mut self, call: &Incoming) -> u16 {
        let words = call.first.get(..usize::from(call.words)).unwrap_or(&[]);
        let k = self.k;
        let done = match (call.badge, call.label, words) {
            (SUPERVISOR, GIVE_BOX, [cell, account]) => {
                let until = self.within(OPEN_WITHIN);
                self.devices.give(&k, (*cell, *account), until)
            }
            (SUPERVISOR, TAKE_BOX, []) => self.devices.take(&k),
            _ => return NOT_SERVED,
        };
        done.map_or(BOX_REFUSED, |()| BOX_DONE)
    }

    /// Wait until the time counter reaches `deadline`, and serve meanwhile:
    /// back with what else there is to hear of, or `TimedOut`.
    ///
    /// # Errors
    /// As [`Root::next`].
    pub fn pause(&mut self, deadline: u64) -> Result<Event, Error> {
        let mut answer = None;
        loop {
            match self.next(answer.as_ref(), deadline)? {
                Event::Called(call) => answer = Some(Message::empty(self.called(&call))),
                other => return Ok(other),
            }
        }
    }

    /// Serve for ever: what the program does when it has started what
    /// it starts. The supervisor is started again when it stops. Back only
    /// with an error that stays, or `PeerGone` when one of the three
    /// below it has stopped, or it too often.
    pub fn serve(&mut self, supervisor: &mut Supervisor) -> Error {
        let mut answer = None;
        let mut failed = 0u32;
        let stays = Error::Kernel(columen_abi::Error::PeerGone);
        // When it is to be started again, if it stopped.
        let mut again = None;
        loop {
            if again.is_some_and(|at| at <= counter()) {
                again = None;
                if supervisor.again(self).is_err() {
                    again = supervisor.stopped(self.hz());
                    if again.is_none() {
                        return stays;
                    }
                }
            }
            match self.next(answer.as_ref(), again.unwrap_or(FOREVER)) {
                Ok(Event::Called(call)) => {
                    answer = Some(Message::empty(self.called(&call)));
                    failed = 0;
                }
                // Nothing goes on without these: who holds which memory
                // is gone with the memory manager, and nothing can be
                // started without the others.
                Ok(Event::Stopped(r) | Event::NotStopped(r, _))
                    if [MANAGER, LOADER, SCHEDULER].contains(&r.badge) =>
                {
                    return stays;
                }
                Ok(Event::Stopped(r) | Event::NotStopped(r, _)) if r.badge == SUPERVISOR => {
                    (answer, failed) = (None, 0);
                    again = supervisor.stopped(self.hz());
                    if again.is_none() {
                        return stays;
                    }
                }
                Ok(Event::Stopped(_) | Event::NotStopped(..) | Event::Stranger(_)) => {
                    answer = None;
                    failed = 0;
                }
                // One caller's trouble is over at the next receive;
                // an error that comes each time is the root task's
                // own.
                Err(Error::Kernel(columen_abi::Error::TimedOut)) if again.is_some() => {
                    (answer, failed) = (None, 0);
                }
                Err(e) => {
                    answer = None;
                    failed = failed.saturating_add(1);
                    if failed >= BUSY_TRIES {
                        return e;
                    }
                    ipc::yield_now(&self.k);
                }
            }
        }
    }
}

/// Whether the error says the thing is no longer there.
fn gone(e: columen_abi::Error) -> bool {
    matches!(
        e,
        columen_abi::Error::EmptySlot | columen_abi::Error::InvalidSlot
    )
}

/// Suspend the cell's thread and take its time off it: a thread that
/// is only suspended would keep the time pinned.
fn stop<G: Gate>(k: &Kernel<'_, G>, cell: &Cell) -> Result<(), Error> {
    again(BUSY_TRIES, || cell.thread.suspend(k), || ipc::yield_now(k))?;
    let unbound = again(BUSY_TRIES, || cell.sched.unbind(k), || ipc::yield_now(k));
    match unbound {
        // It is bound to no thread. This is the cell's own time, made
        // for its thread and bound to no other, so it was taken off
        // before, and that is what was wanted. Of time that others
        // use it would say nothing.
        Err(Error::Kernel(columen_abi::Error::NotMapped)) => Ok(()),
        other => other,
    }
}
