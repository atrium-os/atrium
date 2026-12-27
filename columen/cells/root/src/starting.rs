//! A cell is made: its memory, its CNode, its address space, its
//! thread and the time it has (docs/spec/columen-memory-manager.md
//! §5), from a program that is linked into the root task.
//!
//! Everything it is made of comes out of one grant of memory, so that
//! taking the cell down is taking its grants back.

use crate::grants::Grants;
use crate::{Cell, Root};
use columen_abi::{Access, Error as Status, Rights, SlotAddr, PAGE_SIZE};
use columen_place::{place, Image, Into, Segment};
use columen_rt::cap::{CNode, Cap, ExecGrant, Frame, Kernel, Sched, Thread};
use columen_rt::memory::{Space, Untypeds, BUSY_TRIES};
use columen_rt::record::{self, Entry, Given, Places, MOST_GIVEN};
use columen_rt::slots::Slots;
use columen_rt::start::Begin;
use columen_rt::window::{Fill, Window};
use columen_rt::{again, ipc, Error, Gate};

/// Where a cell's first thread's stack is: above every program
/// (`root/build.rs`), with nothing mapped below it.
pub const STACK: u64 = 0x6000_0000;
/// Its message buffer, with nothing mapped between.
pub const BUFFER: u64 = 0x6002_0000;
/// Its start record, likewise.
pub const RECORD: u64 = 0x6003_0000;
/// Its trap page, likewise.
pub const TRAP_PAGE: u64 = 0x6004_0000;

/// Where in its CNode a cell's way to the root task is.
pub const PARENT: u32 = 1;
/// The slots for a cell's parts, as a power of two.
const PARTS_BITS: u8 = 7;

/// The time a cell's first thread has: so many counts of every so
/// many.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Time {
    /// To run on.
    Own(u64, u64),
    /// Only for when it is left with work and no time: a server's,
    /// which runs on that of whoever calls it.
    Reserve(u64, u64),
}

/// What a cell is started with.
#[derive(Clone, Copy, Debug)]
pub struct Plan<'a> {
    /// Its number, which no other cell has.
    pub number: u64,
    /// Its program.
    pub image: &'a Image<'a>,
    /// The memory everything of it is made from, as a power of two of
    /// bytes.
    pub memory_bits: u8,
    /// Its first thread's stack, likewise: from a page to 64 KiB.
    pub stack_bits: u8,
    /// The slots of its CNode, as a power of two.
    pub slot_bits: u8,
    /// Its time.
    pub time: Time,
    /// What its start record names besides the way to the root task.
    /// Whoever starts it puts that there.
    pub given: &'a [Entry],
}

/// A cell in the making.
pub struct Making {
    /// Its number.
    pub number: u64,
    /// Its memory.
    pub memory: Untypeds,
    /// The slots for its parts, in a CNode made from its memory.
    pub slots: Slots,
    /// Its address space.
    pub space: Space,
    /// Its CNode.
    pub cnode: Cap<CNode>,
    thread: Cap<Thread>,
    sched: Cap<Sched>,
    /// The root task's slots of the two CNodes.
    parts: u32,
    own: u32,
}

impl Making {
    /// Map the root task's trap page at `address`, to be run through
    /// the cell's own grant and ticket, and register it. It is from
    /// the memory the kernel made the root task from, which nobody
    /// takes back: a cell whose trap page goes can never make a call
    /// again.
    ///
    /// # Errors
    /// The kernel's; as [`crate::grants::Grants::give`].
    pub fn trap_page<G: Gate>(
        &mut self,
        root: &mut Root<'_, G>,
        address: u64,
    ) -> Result<(), Error> {
        let page = self.share(root, root.own.trap_page, address, Access::Exec)?;
        self.space.cap().set_trap_page(&root.k, page, None)
    }

    /// Map a frame of the root task's at `address`, to be read or
    /// run, through a grant.
    ///
    /// # Errors
    /// As [`Making::trap_page`].
    pub fn share<G: Gate>(
        &mut self,
        root: &mut Root<'_, G>,
        frame: Cap<Frame>,
        address: u64,
        access: Access,
    ) -> Result<Cap<Frame>, Error> {
        let k = root.k;
        let grant = root.grants.give(&k, self.number, frame, Rights::READ)?;
        let ticket = match access {
            Access::Exec => Some(
                root.grants
                    .give_ticket(&k, self.number, root.own.exec, frame)?,
            ),
            Access::Read | Access::Write => None,
        };
        self.space.map(
            &k,
            &self.memory,
            &mut self.slots,
            grant,
            address,
            access,
            ticket,
        )?;
        Ok(grant)
    }

    /// A fresh frame of `2^bits` bytes, mapped at `address` to be
    /// read and written.
    ///
    /// # Errors
    /// As [`Untypeds::make`] and [`Space::map`].
    pub fn frame<G: Gate>(
        &mut self,
        k: &Kernel<'_, G>,
        bits: u8,
        address: u64,
    ) -> Result<Cap<Frame>, Error> {
        let frame = self.memory.make(k, &mut self.slots, bits)?;
        self.space.map(
            k,
            &self.memory,
            &mut self.slots,
            frame,
            address,
            Access::Write,
            None,
        )?;
        Ok(frame)
    }

    /// Put in what the plan says, with the start record, the stack
    /// and the message buffer of its first thread.
    ///
    /// # Errors
    /// `BadArgument` for a stack that does not fit; as [`place()`].
    pub(crate) fn program<G: Gate>(
        &mut self,
        root: &mut Root<'_, G>,
        plan: &Plan<'_>,
    ) -> Result<Ready, Error> {
        // SAFETY: the gate and the address space are those
        // `Root::begin` was given, the real ones by its contract, and
        // nothing else is ever mapped or used at `WINDOW_AT`.
        let window = unsafe {
            Window::over(
                root.k,
                crate::WINDOW_AT,
                &mut root.space,
                &root.memory,
                &mut root.slots,
            )
        };
        let mut window = window.ok_or(Error::Kernel(Status::BadArgument))?;
        self.images(&root.k, root.own.exec, &mut root.grants, &mut window, plan)?;
        self.beside(root, plan)
    }

    /// The program and the start record.
    pub(crate) fn images<G: Gate, W: Fill>(
        &mut self,
        k: &Kernel<'_, G>,
        exec: Cap<ExecGrant>,
        grants: &mut Grants,
        window: &mut W,
        plan: &Plan<'_>,
    ) -> Result<(), Error> {
        let bad = Error::Kernel(Status::BadArgument);
        let stack = 1u64.checked_shl(u32::from(plan.stack_bits)).ok_or(bad)?;
        let stack_end = STACK.checked_add(stack).ok_or(bad)?;
        if stack_end >= BUFFER {
            return Err(bad);
        }
        let places = Places {
            trap_page: TRAP_PAGE,
            buffer: BUFFER,
            stack: STACK,
            stack_end,
        };
        let mut given = [(Given::Parent, PARENT, plan.number); MOST_GIVEN];
        let count = plan.given.len().saturating_add(1);
        for (to, from) in given.iter_mut().skip(1).zip(plan.given) {
            *to = *from;
        }
        let given = given.get(..count).ok_or(bad)?;
        // The record goes in as the program's constants do: a sealed
        // page that is only read.
        let record = Image {
            entry: 0,
            segments: &[Segment {
                at: RECORD,
                size: PAGE_SIZE,
                bytes: &record::write(&places, given).ok_or(bad)?,
                access: Access::Read,
            }],
        };
        let mut into = Into {
            memory: &self.memory,
            slots: &mut self.slots,
            space: &mut self.space,
        };
        let number = self.number;
        for image in [plan.image, &record] {
            place(k, image, &mut into, window, |frame| {
                grants.give_ticket(k, number, exec, frame)
            })?;
        }
        Ok(())
    }

    /// What is beside the program: its trap page, stack and message
    /// buffer.
    pub(crate) fn beside<G: Gate>(
        &mut self,
        root: &mut Root<'_, G>,
        plan: &Plan<'_>,
    ) -> Result<Ready, Error> {
        let k = root.k;
        let bad = Error::Kernel(Status::BadArgument);
        let stack = 1u64.checked_shl(u32::from(plan.stack_bits)).ok_or(bad)?;
        let stack_end = STACK.checked_add(stack).ok_or(bad)?;
        self.trap_page(root, TRAP_PAGE)?;
        self.frame(&k, plan.stack_bits, STACK)?;
        let buffer = self.frame(&k, 12, BUFFER)?;
        let begin = Begin {
            entry: plan.image.entry,
            stack_end,
            with: [RECORD, 0],
        };
        Ok((buffer, begin, plan.time))
    }

    /// Give it the one capability it begins with: to call the root
    /// task, with its number. Its thread's faults are reported
    /// through a copy.
    fn parent<G: Gate>(&self, root: &mut Root<'_, G>) -> Result<(), Error> {
        let k = root.k;
        let way = root
            .grants
            .give(&k, self.number, root.endpoint, Rights::WRITE)?;
        self.cnode
            .mint(&k, way.slot(), PARENT, Rights::WRITE, self.number)
    }

    /// Put its thread together.
    fn thread<G: Gate>(
        &self,
        root: &Root<'_, G>,
        buffer: Cap<Frame>,
        begin: &Begin,
        time: Time,
    ) -> Result<(), Error> {
        let k = root.k;
        let thread = self.thread;
        thread.set_space(&k, self.space.cap())?;
        again(
            BUSY_TRIES,
            || thread.set_root(&k, self.cnode),
            || ipc::yield_now(&k),
        )?;
        // The thread keeps a copy of the capability with the cell's
        // number: what the cell does to its own changes nothing.
        let numbered = SlotAddr::within(self.own, PARENT).ok_or(Error::NoSlot)?;
        thread.set_fault_endpoint(&k, Some(Cap::at(numbered)))?;
        thread.set_buffer(&k, buffer)?;
        let registers = begin
            .registers()
            .ok_or(Error::Kernel(Status::BadArgument))?;
        thread.write_registers(&k, &registers)?;
        let (Time::Own(budget, period) | Time::Reserve(budget, period)) = time;
        root.own
            .sched_control
            .configure(&k, self.sched, budget, period, root.own.core)?;
        match time {
            Time::Own(..) => thread.bind_sched(&k, self.sched),
            Time::Reserve(..) => thread.set_reserve(&k, self.sched),
        }
    }
}

/// How a cell in the making begins: its message buffer, its first
/// thread's registers and its time.
pub type Ready = (Cap<Frame>, Begin, Time);

impl<G: Gate> Root<'_, G> {
    /// Start a cell from a program that is linked into this one.
    ///
    /// # Errors
    /// As [`Root::make_cell`].
    pub fn start(&mut self, plan: &Plan<'_>) -> Result<(), Error> {
        self.make_cell(
            plan.number,
            plan.memory_bits,
            plan.slot_bits,
            |root, new| new.program(root, plan),
        )
    }

    /// Make a cell out of `2^memory_bits` bytes of its own, with a
    /// CNode of `2^slot_bits` slots. `fill` puts into its address
    /// space what it is to run; then it runs.
    ///
    /// # Errors
    /// [`Error::NoSlot`] before anything is made if a cell has the
    /// number or there are as many as there can be; `fill`'s; the
    /// kernel's. Nothing is left of the cell then, unless
    /// [`Root::unsettled`] went up: its rows are still in the ledger.
    pub fn make_cell(
        &mut self,
        number: u64,
        memory_bits: u8,
        slot_bits: u8,
        fill: impl FnOnce(&mut Self, &mut Making) -> Result<Ready, Error>,
    ) -> Result<(), Error> {
        if !self.room_for(number) {
            return Err(Error::NoSlot);
        }
        let (parts, parts_at) = self.slots.take().ok_or(Error::NoSlot)?;
        let Some((own, own_at)) = self.slots.take() else {
            self.slots.give_back(parts);
            return Err(Error::NoSlot);
        };
        let made = (|| {
            let k = self.k;
            let block = self
                .grants
                .give_memory(&k, number, &self.memory, memory_bits)?;
            let memory = Untypeds::of(block, memory_bits);
            // Its own first: it can be by far the largest thing it has,
            // and behind anything else would leave a gap of its size.
            let cnode = memory.make_at(&k, own_at, slot_bits)?;
            memory.make_at::<CNode, G>(&k, parts_at, PARTS_BITS)?;
            let mut slots = Slots::of_cnode(parts, PARTS_BITS).ok_or(Error::NoSlot)?;
            let mut new = Making {
                number,
                thread: memory.make(&k, &mut slots, 0)?,
                sched: memory.make(&k, &mut slots, 0)?,
                space: Space::new(memory.make(&k, &mut slots, 0)?),
                memory,
                slots,
                cnode,
                parts,
                own,
            };
            let (buffer, begin, time) = fill(self, &mut new)?;
            new.parent(self)?;
            new.thread(self, buffer, &begin, time)?;
            new.thread.resume(&k)?;
            self.look_after(Cell {
                number,
                thread: new.thread,
                sched: new.sched,
                parts: new.parts,
                cnode: new.own,
                stopped: None,
            })
        })();
        if made.is_err() {
            // Everything of it was made from the first of its grants
            // or came through another: with them it is gone, and the
            // two slots are empty.
            match self.grants.take_back(&self.k, number) {
                Ok(_) => {
                    self.slots.give_back(own);
                    self.slots.give_back(parts);
                }
                Err(_) => self.unsettled = self.unsettled.saturating_add(1),
            }
        }
        made
    }
}
