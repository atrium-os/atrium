//! A cell in the making: what it is made of, from memory that is its
//! own, and what is put into it.
//!
//! Who gave it what, and who takes it back, is the business of
//! whoever builds it: the root task has a ledger, another builder its
//! own way ([`Shares`]).

use crate::{place, Image, Into, Segment};
use columen_abi::{Access, Error as Status, SlotAddr, PAGE_SIZE};
use columen_rt::cap::{CNode, Cap, Frame, Kernel, Sched, Thread, Ticket};
use columen_rt::memory::{Space, Untypeds, BUSY_TRIES};
use columen_rt::record::{self, Entry, Given, Places, MOST_GIVEN};
use columen_rt::slots::{Slots, WORDS};
use columen_rt::start::{Begin, WINDOW_AT};
use columen_rt::window::Fill;
use columen_rt::{again, ipc, Error, Gate};

/// Where a program's segments are: from the first address up to, not
/// including, the second.
pub const ROOM: (u64, u64) = (0x20_0000, 0x4000_0000);
/// Where a cell's first thread's stack is: above every program, with
/// nothing mapped below it.
pub const STACK: u64 = 0x6000_0000;
/// Its message buffer, with nothing mapped between.
pub const BUFFER: u64 = 0x6002_0000;
/// Its start record, likewise.
pub const RECORD: u64 = 0x6003_0000;
/// Its trap page, likewise.
pub const TRAP_PAGE: u64 = 0x6004_0000;
// A program ends before all of it, so a file with a segment there or
// in the cell's window is refused when it is read.
const _: () = assert!(ROOM.1 <= STACK);
// What a cell maps itself is beyond all of it.
const _: () = assert!(TRAP_PAGE + PAGE_SIZE <= WINDOW_AT);

/// Where in its CNode a cell's way to the root task is.
pub const PARENT: u32 = 1;
/// The slots for a small cell's parts, as a power of two.
pub const PARTS_BITS: u8 = 7;

/// How whoever builds a cell gives it what is not made from its
/// memory. The capability goes into a slot of the cell's parts, or
/// wherever the builder keeps account of it.
pub trait Shares<G: Gate> {
    /// A capability to `frame` for this cell alone, to be read.
    ///
    /// # Errors
    /// The builder's; the kernel's.
    fn share<const S: usize>(
        &mut self,
        k: &Kernel<'_, G>,
        parts: &mut Slots<S>,
        frame: Cap<Frame>,
    ) -> Result<Cap<Frame>, Error>;

    /// A ticket to run `frame`, which is sealed, in this cell.
    ///
    /// # Errors
    /// The builder's; the kernel's.
    fn vouch<const S: usize>(
        &mut self,
        k: &Kernel<'_, G>,
        parts: &mut Slots<S>,
        frame: Cap<Frame>,
    ) -> Result<Ticket, Error>;
}

/// What a cell is to run.
#[derive(Clone, Copy, Debug)]
pub struct Program<'a> {
    /// Its program.
    pub image: &'a Image<'a>,
    /// Its first thread's stack, as a power of two of bytes: from a
    /// page to 64 KiB.
    pub stack_bits: u8,
    /// The number of its way to its parent, in slot [`PARENT`].
    pub number: u64,
    /// What else its start record names. Whoever builds the cell puts
    /// that there.
    pub given: &'a [Entry],
}

impl Program<'_> {
    /// Where its stack ends.
    fn stack_end(&self) -> Option<u64> {
        let stack = 1u64.checked_shl(u32::from(self.stack_bits))?;
        STACK.checked_add(stack).filter(|end| *end < BUFFER)
    }
}

/// How a cell begins: its message buffer and its first thread's
/// registers.
pub type Ready = (Cap<Frame>, Begin);

/// A cell in the making.
pub struct Making<const N: usize = 1, const S: usize = WORDS> {
    /// Its memory.
    pub memory: Untypeds<N>,
    /// The slots for its parts, in a CNode made from its memory.
    pub slots: Slots<S>,
    /// Its address space.
    pub space: Space,
    /// Its CNode.
    pub cnode: Cap<CNode>,
    /// Its first thread.
    pub thread: Cap<Thread>,
}

impl<const N: usize, const S: usize> Making<N, S> {
    /// Begin one from `memory`: its CNode in the slot `own` of the
    /// builder's root CNode, and the CNode for its parts in the slot
    /// `parts` there, both empty. With each the number of its slots,
    /// as a power of two.
    ///
    /// # Errors
    /// [`Error::NoSlot`]; the kernel's. What was made until then goes
    /// with the memory.
    pub fn begin<G: Gate>(
        k: &Kernel<'_, G>,
        memory: Untypeds<N>,
        (parts, parts_bits): (u32, u8),
        (own, own_bits): (u32, u8),
    ) -> Result<Self, Error> {
        // Its own first: it can be by far the largest thing it has,
        // and behind anything else would leave a gap of its size.
        let cnode = memory.make_at(k, SlotAddr::root(own), own_bits)?;
        memory.make_at::<CNode, G>(k, SlotAddr::root(parts), parts_bits)?;
        let mut slots = Slots::of_cnode(parts, parts_bits).ok_or(Error::NoSlot)?;
        Ok(Making {
            thread: memory.make(k, &mut slots, 0)?,
            space: Space::new(memory.make(k, &mut slots, 0)?),
            memory,
            slots,
            cnode,
        })
    }

    /// Map the builder's trap page at `address`, to be run, and
    /// register it. It has to be one that nobody takes back: a cell
    /// whose trap page goes can never make a call again.
    ///
    /// # Errors
    /// As [`Making::share`].
    pub fn trap_page<G: Gate>(
        &mut self,
        k: &Kernel<'_, G>,
        shares: &mut impl Shares<G>,
        page: Cap<Frame>,
        address: u64,
    ) -> Result<(), Error> {
        let page = self.share(k, shares, page, address, Access::Exec)?;
        self.space.cap().set_trap_page(k, page, None)
    }

    /// Map a frame of the builder's at `address`, to be read or run.
    ///
    /// # Errors
    /// Those of [`Shares`]; as [`Space::map`].
    pub fn share<G: Gate>(
        &mut self,
        k: &Kernel<'_, G>,
        shares: &mut impl Shares<G>,
        frame: Cap<Frame>,
        address: u64,
        access: Access,
    ) -> Result<Cap<Frame>, Error> {
        let share = shares.share(k, &mut self.slots, frame)?;
        let ticket = match access {
            Access::Exec => Some(shares.vouch(k, &mut self.slots, frame)?),
            Access::Read | Access::Write => None,
        };
        self.space.map(
            k,
            &self.memory,
            &mut self.slots,
            share,
            address,
            access,
            ticket,
        )?;
        Ok(share)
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

    /// The program and the start record, each frame of it written
    /// through `window` and out of the builder's reach before it is
    /// mapped here.
    ///
    /// # Errors
    /// `BadArgument` for a stack that does not fit or more than a
    /// record names; as [`place()`].
    pub fn images<G: Gate>(
        &mut self,
        k: &Kernel<'_, G>,
        shares: &mut impl Shares<G>,
        window: &mut impl Fill,
        program: &Program<'_>,
    ) -> Result<(), Error> {
        let bad = Error::Kernel(Status::BadArgument);
        let places = Places {
            trap_page: TRAP_PAGE,
            buffer: BUFFER,
            stack: STACK,
            stack_end: program.stack_end().ok_or(bad)?,
        };
        let mut given = [(Given::Parent, PARENT, program.number); MOST_GIVEN];
        let count = program.given.len().saturating_add(1);
        for (to, from) in given.iter_mut().skip(1).zip(program.given) {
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
        for image in [program.image, &record] {
            place(k, image, &mut into, window, |slots, frame| {
                shares.vouch(k, slots, frame)
            })?;
        }
        Ok(())
    }

    /// What is beside the program: its trap page, stack and message
    /// buffer.
    ///
    /// # Errors
    /// `BadArgument` for a stack that does not fit; as
    /// [`Making::trap_page`] and [`Making::frame`].
    pub fn beside<G: Gate>(
        &mut self,
        k: &Kernel<'_, G>,
        shares: &mut impl Shares<G>,
        trap_page: Cap<Frame>,
        program: &Program<'_>,
    ) -> Result<Ready, Error> {
        let bad = Error::Kernel(Status::BadArgument);
        let stack_end = program.stack_end().ok_or(bad)?;
        self.trap_page(k, shares, trap_page, TRAP_PAGE)?;
        self.frame(k, program.stack_bits, STACK)?;
        let buffer = self.frame(k, 12, BUFFER)?;
        let begin = Begin {
            entry: program.image.entry,
            stack_end,
            with: [RECORD, 0],
        };
        Ok((buffer, begin))
    }

    /// Put its thread together, with its time in `sched`: to run on,
    /// or as a reserve. Its faults go where slot [`PARENT`]
    /// of its CNode leads. It does not
    /// run yet.
    ///
    /// # Errors
    /// The kernel's.
    pub fn thread<G: Gate>(
        &self,
        k: &Kernel<'_, G>,
        (buffer, begin): &Ready,
        sched: Cap<Sched>,
        reserve: bool,
    ) -> Result<(), Error> {
        let thread = self.thread;
        thread.set_space(k, self.space.cap())?;
        again(
            BUSY_TRIES,
            || thread.set_root(k, self.cnode),
            || ipc::yield_now(k),
        )?;
        // The thread keeps a copy of its own: what the cell does to its
        // way to its parent changes nothing.
        let parent = SlotAddr::within(self.cnode.slot().index(), PARENT).ok_or(Error::NoSlot)?;
        again(
            BUSY_TRIES,
            || thread.set_fault_endpoint(k, Some(Cap::at(parent))),
            || ipc::yield_now(k),
        )?;
        thread.set_buffer(k, *buffer)?;
        let registers = begin
            .registers()
            .ok_or(Error::Kernel(Status::BadArgument))?;
        thread.write_registers(k, &registers)?;
        if reserve {
            thread.set_reserve(k, sched)
        } else {
            thread.bind_sched(k, sched)
        }
    }
}
