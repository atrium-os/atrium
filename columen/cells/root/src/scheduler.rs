//! The start of the scheduler, which says who has how much of each
//! core (docs/spec/columen-scheduler.md §4, §13).

use crate::memory::{bytes_for, STACK_BITS, START};
use crate::starting::Plan;
use crate::{loader, memory, Root, KEPT_BITS};
use columen_abi::{Error as Status, Rights};
use columen_place::Image;
use columen_rt::cap::{Cap, Endpoint, Kernel, Sched, SchedControl, Untyped};
use columen_rt::record::{Entry, Given, MOST_GIVEN};
use columen_rt::{Error, Gate};
use columen_scheduler::calls::READY;
use columen_scheduler::client::Way;
use columen_scheduler::{levels, parts, Asker, Class, CORES, MOST_DEADLINE, TIMES, WHOLE};

include!(concat!(env!("OUT_DIR"), "/SCHEDULER_IMAGE.rs"));

/// The scheduler's number among the cells.
pub const SCHEDULER: u64 = 3;
/// The root task's number as an asker.
const ASKER: u64 = 1;

/// The slots of its CNode for what it is started with; from [`FIRST`]
/// on what is empty. Slot 1 is every cell's way to the root task.
const ROOT: u32 = 2;
const OWN: u32 = 3;
const SERVES: u32 = 4;
const CONTROL: u32 = 5;
const FIRST: u32 = 6;
/// How many slots there are: one for each time, and as many again for
/// the rest.
const SLOT_BITS: u8 = 7;
const _: () = assert!(TIMES * 2 == 1 << SLOT_BITS);
/// The memory for what it makes itself: every context there can be,
/// and who it serves.
const OWN_BITS: u8 = 14;
/// Its time once it is ready, for what nobody lends it any, in
/// microseconds: a 16th. Its longest call takes 0.12 milliseconds on
/// a real processor (docs/spec/columen-scheduler.md §15); a budget
/// that is little more than the way into the cell and out of it gets
/// nothing done (kernel spec §8.2, point 3a).
const RESERVE: (u64, u64) = (1000, 16_000);

/// The scheduler, as the root task has it.
#[derive(Debug)]
pub struct Scheduler {
    /// The way to it.
    pub way: Way,
    /// Its endpoint, without a badge and with the owner's right: other
    /// askers' ways are made from it.
    pub endpoint: Cap<Endpoint>,
    /// The badge of `way`: the root task as an asker.
    pub badge: u64,
    /// How many times there can be.
    pub times: u64,
    control: Control,
}

/// The right to give time. There is one, it is not copied, and what it
/// is a name for is seen here only: the root task has it until the
/// scheduler runs, and from then on [`Scheduler`], which can start the
/// scheduler again with it and nothing else.
#[derive(Debug)]
pub(crate) struct Control(Cap<SchedControl>);

impl Control {
    /// The one, from what the kernel named at the start.
    pub(crate) const fn of(control: Cap<SchedControl>) -> Control {
        Control(control)
    }

    /// As the call of this name.
    pub(crate) fn configure<G: Gate>(
        &self,
        k: &Kernel<'_, G>,
        sched: Cap<Sched>,
        (budget, period): (u64, u64),
        core: u32,
    ) -> Result<(), Error> {
        self.0.configure(k, sched, budget, period, core)
    }

    /// As the call of this name.
    #[cfg(feature = "test-kernel")]
    pub(crate) fn interrupt_time<G: Gate>(
        &self,
        k: &Kernel<'_, G>,
        core: u32,
    ) -> Result<u64, Error> {
        self.0.interrupt_time(k, core)
    }

    /// As the call of this name.
    pub(crate) fn set_priority<G: Gate>(
        &self,
        k: &Kernel<'_, G>,
        sched: Cap<Sched>,
        (level, most): (u8, u8),
    ) -> Result<(), Error> {
        self.0.set_priority(k, sched, level, most)
    }

    /// As the call of this name.
    #[cfg(feature = "test-kernel")]
    pub(crate) fn set_second<G: Gate>(
        &self,
        k: &Kernel<'_, G>,
        first: Cap<Sched>,
        second: Option<Cap<Sched>>,
    ) -> Result<(), Error> {
        self.0.set_second(k, first, second)
    }

    /// As the call of this name.
    #[cfg(feature = "test-kernel")]
    pub(crate) fn set_number<G: Gate>(
        &self,
        k: &Kernel<'_, G>,
        sched: Cap<Sched>,
        number: u64,
    ) -> Result<(), Error> {
        self.0.set_number(k, sched, number)
    }
}

/// The root task as an asker: any class, all times and all there is of
/// a core. It does not say who is in front.
fn own_badge() -> u64 {
    let most = u8::try_from(TIMES).unwrap_or(u8::MAX);
    let all = u8::try_from(MOST_DEADLINE).unwrap_or(0);
    Asker::new(ASKER, &Class::ALL, most, all).badge()
}

impl Scheduler {
    /// Start it again, after it stopped or in the middle of its work.
    /// Every time it gave is gone: whoever had one asks again, through
    /// the way it has.
    ///
    /// # Errors
    /// As [`Root::start_scheduler`]. The root task can give time
    /// again then, until it starts a scheduler.
    pub fn again<G: Gate>(self, root: &mut Root<'_, G>) -> Result<Scheduler, Error> {
        let (endpoint, way) = (self.endpoint, self.way);
        self.stopped(root)?;
        root.run_scheduler(endpoint, way)
    }

    /// Take it down: its memory goes, and with it every time.
    fn stopped<G: Gate>(self, root: &mut Root<'_, G>) -> Result<(), Error> {
        root.control = Some(self.control);
        match root.take_down(SCHEDULER) {
            Ok(_) | Err(Error::Kernel(Status::EmptySlot)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// How long `core` was with interrupts, which is in nobody's time.
    ///
    /// # Errors
    /// The kernel's.
    #[cfg(feature = "test-kernel")]
    pub(crate) fn interrupt_time<G: Gate>(
        &self,
        k: &Kernel<'_, G>,
        core: u32,
    ) -> Result<u64, Error> {
        self.control.interrupt_time(k, core)
    }

    /// Put other words into a time that it gave, which it does not
    /// know of: the bad picker the loads are tried against, whose
    /// slices it would never give.
    ///
    /// # Errors
    /// The kernel's.
    #[cfg(feature = "loads")]
    pub(crate) fn configure<G: Gate>(
        &self,
        k: &Kernel<'_, G>,
        sched: Cap<Sched>,
        words: (u64, u64),
        core: u32,
    ) -> Result<(), Error> {
        self.control.configure(k, sched, words, core)
    }

    /// Put a time that it gave at a level it has no class for.
    ///
    /// # Errors
    /// The kernel's.
    #[cfg(feature = "loads")]
    pub(crate) fn raise<G: Gate>(
        &self,
        k: &Kernel<'_, G>,
        sched: Cap<Sched>,
        level: u8,
    ) -> Result<(), Error> {
        self.control.set_priority(k, sched, (level, level))
    }

    /// Take it down for good, which only a test does.
    ///
    /// # Errors
    /// The kernel's.
    #[cfg(feature = "test-kernel")]
    pub fn down<G: Gate>(self, root: &mut Root<'_, G>) -> Result<(), Error> {
        let slots = [self.way.0.slot(), self.endpoint.slot()];
        self.stopped(root)?;
        root.own.thread.set_priority(&root.k, 0, root.own.thread)?;
        for slot in slots {
            root.own.root.delete(&root.k, slot.index())?;
            root.slots.give_back(slot.index());
        }
        Ok(())
    }
}

impl<G: Gate> Root<'_, G> {
    /// Start the scheduler, and wait until it is ready. After the
    /// memory manager and the loader: from then on every time comes
    /// from there, and the root task can make no cell with
    /// [`Root::make_cell`] any more.
    ///
    /// # Errors
    /// `NoMemory` if what the root task keeps is not enough, before
    /// anything is made; as [`Root::make_cell`]; `PeerGone` if it
    /// stopped, or [`Error::BadAnswer`] with what it said if it was
    /// not that it is ready.
    pub fn start_scheduler(&mut self) -> Result<Scheduler, Error> {
        let k = self.k;
        let endpoint: Cap<Endpoint> = self.memory.make(&k, &mut self.slots, 0)?;
        let (way, way_at) = self.slots.take().ok_or(Error::NoSlot)?;
        let ask = Rights::WRITE.union(Rights::GRANT);
        self.own
            .root
            .mint(&k, endpoint.slot(), way, ask, own_badge())?;
        self.run_scheduler(endpoint, Way(Cap::at(way_at)))
    }

    fn run_scheduler(&mut self, endpoint: Cap<Endpoint>, way: Way) -> Result<Scheduler, Error> {
        let k = self.k;
        // It hears of faults and starts what stopped: above the cells
        // that get their time from here on, but for the deadlines.
        let own = self.own.thread;
        own.set_priority(&k, levels::ROOT, own)?;
        let short = Error::Kernel(Status::NoMemory);
        let bytes = bytes_for(&SCHEDULER_IMAGE, SLOT_BITS, STACK_BITS).ok_or(short)?;
        let bytes = bytes.checked_add(1 << OWN_BITS).ok_or(short)?;
        let whole = bytes.checked_next_power_of_two().ok_or(short)?;
        if whole > 1 << (KEPT_BITS - 3) {
            return Err(short);
        }
        let memory_bits = u8::try_from(whole.trailing_zeros()).map_err(|_| short)?;
        let rate = self.hz();
        let control = self.control.as_ref();
        let control = control.ok_or(Error::Kernel(Status::NoRights))?.0;

        let mut given: [Entry; MOST_GIVEN] = [(Given::Root, ROOT, 0); MOST_GIVEN];
        let named = [
            (Given::Root, ROOT, 0),
            (Given::Memory, OWN, u64::from(OWN_BITS)),
            (Given::Serves, SERVES, 0),
            (Given::Control, CONTROL, rate),
            (Given::Free, FIRST, 1 << SLOT_BITS),
        ];
        // What is out already, core by core, as far as there is room
        // to say it: cores beyond that are not given out.
        let (mut cores, mut count) = (0u32, named.len());
        for core in 0..self.cores.count.min(u32::try_from(CORES).unwrap_or(0)) {
            let out = self.out_on(core);
            if out != 0 {
                let Some(place) = given.get_mut(count).filter(|_| count < MOST_GIVEN - 2) else {
                    break;
                };
                *place = (
                    Given::Spoken,
                    CONTROL,
                    u64::from(core) << 32 | u64::from(out),
                );
                count = count.saturating_add(1);
            }
            cores = cores.saturating_add(1);
        }
        for (place, entry) in given.iter_mut().zip(named) {
            *place = entry;
        }
        if let Some(place) = given.get_mut(count) {
            *place = (Given::Cores, CONTROL, u64::from(cores));
            count = count.saturating_add(1);
        }
        let given = given.get(..count).ok_or(Error::NoSlot)?;

        self.make_cell(SCHEDULER, memory_bits, SLOT_BITS, |root, new| {
            let cnode = new.cnode;
            let change = Rights::READ.union(Rights::WRITE);
            cnode.copy(&k, cnode.slot(), ROOT, change)?;
            let block: Cap<Untyped> = new.memory.make(&k, &mut new.slots, OWN_BITS)?;
            cnode.copy_owner(&k, block.slot(), OWN, Rights::ALL)?;
            // Everything else is the root task's: a row in the ledger.
            let grants = &mut root.grants;
            let serves = grants.give(&k, SCHEDULER, endpoint, Rights::ALL)?;
            cnode.copy_owner(&k, serves.slot(), SERVES, Rights::ALL)?;
            let gives = grants.give(&k, SCHEDULER, control, Rights::WRITE)?;
            cnode.copy(&k, gives.slot(), CONTROL, Rights::WRITE)?;
            let plan = Plan {
                number: SCHEDULER,
                image: &SCHEDULER_IMAGE,
                memory_bits,
                stack_bits: STACK_BITS,
                slot_bits: SLOT_BITS,
                time: root.reserve(START),
                given,
            };
            root.fill(new, &plan)
        })?;
        let [times, ..] = self.ready(SCHEDULER, (READY, 1), RESERVE)?;
        let control = self.control.take();
        let control = control.ok_or(Error::Kernel(Status::NoRights))?;
        Ok(Scheduler {
            way,
            endpoint,
            badge: own_badge(),
            times,
            control,
        })
    }

    /// The parts of a core that are out before the scheduler gives
    /// any: the servers' reserves there, and
    /// the whole of a core that does not run.
    pub(crate) fn out_on(&self, core: u32) -> u32 {
        if !self.runs(core) {
            return WHOLE;
        }
        let servers = [
            (memory::MANAGER, memory::RESERVE),
            (loader::LOADER, loader::RESERVE),
            (SCHEDULER, RESERVE),
        ];
        let here = servers
            .iter()
            .filter(|(server, _)| self.reserve_core(*server) == core);
        here.fold(0, |all, (_, (budget, period))| {
            parts(*budget, *period).saturating_add(all)
        })
    }

    /// The core a server's reserve is on: each on another, as far as
    /// there are cores, so that no core has the worst case of all of
    /// them (docs/spec/columen-scheduler.md §23). The scheduler's, which
    /// is the smallest, is on the root task's.
    pub(crate) fn reserve_core(&self, server: u64) -> u32 {
        self.core_after(match server {
            memory::MANAGER => 1,
            loader::LOADER => 2,
            _ => 0,
        })
    }
}
