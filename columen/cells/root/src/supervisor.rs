//! The start of the supervisor, which starts everything else
//! (docs/spec/columen-supervisor.md §2, §7), and its next start when it
//! stops.

use crate::loader::Loader;
use crate::memory::{bytes_for, STACK_BITS};
use crate::scheduler::Scheduler;
use crate::starting::{Plan, Time};
use crate::{Event, Root, KEPT_BITS};
use columen_abi::{Error as Status, Rights, FOREVER};
use columen_place::Image;
use columen_rt::arch::own::counter;
use columen_rt::cap::{Cap, Endpoint, Sched, Untyped};
use columen_rt::ipc::{self, HandedOver, Message};
use columen_rt::record::{Entry, Given, MOST_GIVEN};
use columen_rt::secret::Secret;
use columen_rt::{Error, Gate};
use columen_scheduler::client::No;
#[cfg(feature = "test-kernel")]
use columen_scheduler::client::Way;
use columen_scheduler::Class;
use columen_supervisor::calls::{MOST_NAMES, NAMES_FROM, SERVES, TO_LOADER, TO_SCHEDULER};
use columen_supervisor::plan::REGIONS_BITS;
#[cfg(feature = "test-kernel")]
use columen_supervisor::FIRST_NUMBER;
use columen_supervisor::{Failures, Ran, STARTS_BITS};

include!(concat!(env!("OUT_DIR"), "/SUPERVISOR_IMAGE.rs"));
#[cfg(feature = "test-kernel")]
include!(concat!(env!("OUT_DIR"), "/SUPERVISOR_NETWORK_IMAGE.rs"));

/// The supervisor's number among the cells.
pub const SUPERVISOR: u64 = 4;
/// Its badge with the loader: the same for each that is started, so
/// that it finds what the last one had.
pub(crate) const ASKER: u64 = 2;
/// The number of its time among the root task's with the scheduler.
const TIME: u64 = 1 << 32;
/// Its time, in microseconds: a deadline, so that busy apps can't keep
/// a service down.
const DEADLINE: (u64, u64) = (2000, 20_000);

/// The slots of its CNode for what it is started with; from [`FIRST`] on
/// they are empty. Slot 1 is every cell's way to the root task.
const ROOT: u32 = 2;
const OWN: u32 = 3;
const HEARS: u32 = 4;
const LOADER: u32 = 5;
const SCHEDULER: u32 = 6;
const SHARED: u32 = 7;
const NAMES: u32 = 8;
const FIRST: u32 = NAMES + 16;
const _: () = assert!(MOST_NAMES == 16);
/// How many slots there are.
const SLOT_BITS: u8 = 10;
/// The memory for what it makes itself: Reply objects.
const OWN_BITS: u8 = 14;
/// How long it has to be ready, and how long a call to the scheduler can
/// take, in nanoseconds.
const READY_WITHIN: u64 = 5_000_000_000;
/// The last start of it there can be, so that no cell's number is ever
/// used twice.
const LAST: u64 = 1 << 15;

/// The supervisor, as the root task has it. The endpoints are made from
/// the root task's memory: they outlive it.
#[derive(Debug)]
pub struct Supervisor {
    /// Its program, with its plan.
    image: &'static Image<'static>,
    /// Where cells speak to it.
    pub(crate) endpoint: Cap<Endpoint>,
    /// The endpoints for the names that its plan has, without a badge
    /// and with the owner's right.
    pub names: [Cap<Endpoint>; MOST_NAMES],
    /// The memory for what its cells share with each other: each
    /// supervisor makes that anew.
    shared: Cap<Untyped>,
    /// The loader's.
    loader: Cap<Endpoint>,
    /// The scheduler's endpoint.
    pub(crate) scheduler: Cap<Endpoint>,
    /// What it runs on.
    time: Cap<Sched>,
    /// How often it was started.
    pub started: u64,
    /// How many entries its plan has.
    pub entries: u64,
    ran: Ran,
    failures: Failures,
}

/// An error of the scheduler's client as one of the runtime's.
fn no(e: No) -> Error {
    match e {
        No::Call(e) => e,
        No::Failed(word) => Error::BadAnswer(word),
        No::Limit => Error::Kernel(Status::NoMemory),
        _ => Error::BadAnswer(1),
    }
}

impl<G: Gate> Root<'_, G> {
    /// Start the supervisor, and wait until it is there. After the
    /// scheduler, which gives it its time.
    ///
    /// # Errors
    /// `NoMemory` if what the root task keeps is not enough, or no core
    /// has room for its time; as [`Root::make_cell`]; `PeerGone` if it
    /// stopped, or [`Error::BadAnswer`] with what it said if it was not
    /// that it is there.
    pub fn start_supervisor(
        &mut self,
        loader: &Loader,
        scheduler: &Scheduler,
    ) -> Result<Supervisor, Error> {
        let k = self.k;
        let endpoint: Cap<Endpoint> = self.memory.make(&k, &mut self.slots, 0)?;
        let mut names = [endpoint; MOST_NAMES];
        for name in &mut names {
            *name = self.memory.make(&k, &mut self.slots, 0)?;
        }
        let shared = self.memory.make(&k, &mut self.slots, REGIONS_BITS)?;
        let (_, time) = self.slots.take().ok_or(Error::NoSlot)?;
        let words = self.counts(DEADLINE);
        let until = self.within(READY_WITHIN);
        let what = (TIME, Class::Deadline);
        let given = scheduler.way.time(&k, what, words, None, time, until);
        given.map_err(no)?;
        let mut it = Supervisor {
            image: &SUPERVISOR_IMAGE,
            endpoint,
            names,
            shared,
            loader: loader.endpoint,
            scheduler: scheduler.endpoint,
            time: Cap::at(time),
            started: 0,
            entries: 0,
            ran: Ran::NEVER,
            failures: Failures::NONE,
        };
        self.run_supervisor(&mut it)?;
        Ok(it)
    }

    /// The deadline so many nanoseconds from now.
    pub(crate) fn within(&self, nanoseconds: u64) -> u64 {
        let clock = self.clock.as_ref();
        let at = clock.and_then(|c| c.after(counter(), nanoseconds));
        at.unwrap_or(FOREVER)
    }

    fn run_supervisor(&mut self, it: &mut Supervisor) -> Result<(), Error> {
        let k = self.k;
        let short = Error::Kernel(Status::NoMemory);
        let bytes = bytes_for(it.image, SLOT_BITS, STACK_BITS).ok_or(short)?;
        let bytes = bytes.checked_add(1 << OWN_BITS).ok_or(short)?;
        let whole = bytes.checked_next_power_of_two().ok_or(short)?;
        // A quarter of all that the root task keeps, and twice what the
        // servers may have: its plan can have whole programs in it. The
        // other servers and one of them started anew are to fit beside it.
        if whole > 1 << (KEPT_BITS - 2) {
            return Err(short);
        }
        let memory_bits = u8::try_from(whole.trailing_zeros()).map_err(|_| short)?;
        let before = it.started;
        if before >= LAST {
            return Err(Error::NoSlot);
        }

        let mut given: [Entry; MOST_GIVEN] = [(Given::Root, ROOT, 0); MOST_GIVEN];
        let named = [
            (Given::Memory, OWN, u64::from(OWN_BITS)),
            (Given::Block, SHARED, u64::from(REGIONS_BITS)),
            (Given::Serves, HEARS, 0),
            (Given::Service, LOADER, TO_LOADER),
            (Given::Service, SCHEDULER, TO_SCHEDULER),
            (Given::Free, FIRST, 1 << SLOT_BITS),
        ];
        let names = (NAMES..FIRST).zip(NAMES_FROM..);
        let names = names.map(|(slot, number)| (Given::Service, slot, number));
        let mut count = 1usize;
        for (place, entry) in given.iter_mut().skip(1).zip(named.into_iter().chain(names)) {
            *place = entry;
            count = count.saturating_add(1);
        }
        let given = given.get(..count).ok_or(Error::NoSlot)?;

        // Counted before it can start anything: a number is never used
        // twice, whatever goes wrong from here on.
        it.started = before.saturating_add(1);
        self.make_cell(SUPERVISOR, memory_bits, SLOT_BITS, |root, new| {
            let cnode = new.cnode;
            let change = Rights::READ.union(Rights::WRITE);
            cnode.copy(&k, cnode.slot(), ROOT, change)?;
            let block: Cap<Untyped> = new.memory.make(&k, &mut new.slots, OWN_BITS)?;
            cnode.copy_owner(&k, block.slot(), OWN, Rights::ALL)?;
            // Everything else is the root task's: a row in the ledger.
            // What it makes of these goes with them.
            let ask = Rights::WRITE.union(Rights::GRANT);
            let grants = &mut root.grants;
            let loader = grants.give(&k, SUPERVISOR, it.loader, ask)?;
            cnode.mint(&k, loader.slot(), LOADER, ask, ASKER)?;
            let shared = grants.give(&k, SUPERVISOR, it.shared, Rights::ALL)?;
            cnode.copy_owner(&k, shared.slot(), SHARED, Rights::ALL)?;
            let owned = [(HEARS, it.endpoint), (SCHEDULER, it.scheduler)];
            for (to, from) in owned.into_iter().chain((NAMES..).zip(it.names)) {
                let mine = grants.give(&k, SUPERVISOR, from, Rights::ALL)?;
                cnode.copy_owner(&k, mine.slot(), to, Rights::ALL)?;
            }
            let plan = Plan {
                number: SUPERVISOR,
                image: it.image,
                memory_bits,
                stack_bits: STACK_BITS,
                slot_bits: SLOT_BITS,
                time: Time::Given(it.time),
                given,
            };
            root.fill(new, &plan)
        })?;

        let gone = Error::Kernel(Status::PeerGone);
        let until = self.within(READY_WITHIN);
        it.entries = match self.next(None, until)? {
            Event::Called(m) if m.badge == SUPERVISOR && m.label == SERVES && m.words == 1 => {
                let [entries, ..] = m.first;
                entries
            }
            Event::Called(m) => return Err(Error::BadAnswer(u64::from(m.label))),
            _ => return Err(gone),
        };
        // What the kernel drew stays here: of it each supervisor of this
        // start of the machine is told the same.
        let [a, b, c, d] = *self.seed.words();
        let Secret([first, last]) = Secret([a ^ c, b ^ d]).for_one(SUPERVISOR);
        let answer = Message {
            label: SERVES,
            words: &[before << STARTS_BITS, self.hz(), first, last],
            caps: &[],
        };
        it.ran.starts(counter());
        // It may call at once: that is for whoever serves.
        match ipc::hand_over(&k, self.reply, &self.nobody, &answer, &mut 0)? {
            HandedOver::Whole => Ok(()),
            _ => Err(gone),
        }
    }
}

impl Supervisor {
    /// It stopped, now: when it is to be started again, or nothing if it
    /// did so too often.
    pub fn stopped(&mut self, hz: u64) -> Option<u64> {
        let now = counter();
        self.ran.ends(now);
        let wait = self.failures.one_more(self.ran.until(now), hz)?;
        Some(now.saturating_add(wait))
    }

    /// Start it again. It ends every cell that the last one started, and
    /// starts them anew.
    ///
    /// # Errors
    /// As [`Root::start_supervisor`].
    pub fn again<G: Gate>(&mut self, root: &mut Root<'_, G>) -> Result<(), Error> {
        match root.take_down(SUPERVISOR) {
            // The last start did not come so far.
            Ok(_) | Err(Error::Kernel(Status::EmptySlot)) => {}
            Err(e) => return Err(e),
        }
        // Whoever manages the devices is ended by the next one, which
        // starts with nothing given.
        root.devices.take(&root.k)?;
        root.run_supervisor(self)
    }

    /// End it and every cell it started, and start another with another plan
    /// in its place: it has the same names to give. Only a test does that.
    ///
    /// # Errors
    /// As [`Root::start_supervisor`].
    #[cfg(feature = "test-kernel")]
    pub fn becomes<G: Gate>(
        &mut self,
        root: &mut Root<'_, G>,
        image: &'static Image<'static>,
    ) -> Result<(), Error> {
        root.take_down(SUPERVISOR)?;
        root.devices.take(&root.k)?;
        let soon = root.within(READY_WITHIN);
        // The next one knows of no more than its own plan has.
        let way = self.end_all(root, soon)?.slot().index();
        root.own.root.delete(&root.k, way)?;
        root.slots.give_back(way);
        self.image = image;
        root.run_supervisor(self)
    }

    /// End every cell it started, by a way to the loader that is made for
    /// this and is the caller's then.
    #[cfg(feature = "test-kernel")]
    fn end_all<G: Gate>(&self, root: &mut Root<'_, G>, soon: u64) -> Result<Cap<Endpoint>, Error> {
        let k = root.k;
        let (way, at) = root.slots.take().ok_or(Error::NoSlot)?;
        let from = self.loader.slot();
        root.own.root.mint(&k, from, way, Rights::WRITE, ASKER)?;
        let loader: Cap<Endpoint> = Cap::at(at);
        for cell in 1..=self.entries {
            let ended = columen_loader::client::Asker(loader).end(&k, cell, || soon);
            ended.map_err(|_| Error::BadAnswer(cell))?;
        }
        Ok(loader)
    }

    /// Take it down for good with every cell it started, which only a
    /// test does.
    ///
    /// # Errors
    /// The kernel's, and the servers'.
    #[cfg(feature = "test-kernel")]
    pub fn down<G: Gate>(self, root: &mut Root<'_, G>, asks: Way) -> Result<(), Error> {
        let k = root.k;
        root.take_down(SUPERVISOR)?;
        root.devices.take(&k)?;
        let soon = root.within(READY_WITHIN);
        let loader = self.end_all(root, soon)?;
        let mine = [loader, self.endpoint].into_iter().chain(self.names);
        let way = Way(self.scheduler);
        way.leave(&k, 0, || soon).map_err(no)?;
        // Whoever asked by a number that it gave.
        let all = (FIRST_NUMBER, columen_scheduler::LAST_NUMBER);
        while way.leave_all_step(&k, all, soon).map_err(no)? != 0 {
            if counter() >= soon {
                return Err(Error::Kernel(Status::TimedOut));
            }
        }
        asks.end(&k, TIME, || soon).map_err(no)?;
        // The time's slot went empty with it.
        root.slots.give_back(self.time.slot().index());
        let mine = mine.map(|cap| cap.slot());
        for slot in mine.chain([self.shared.slot()]) {
            root.own.root.delete(&k, slot.index())?;
            root.slots.give_back(slot.index());
        }
        Ok(())
    }
}
