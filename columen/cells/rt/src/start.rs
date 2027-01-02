//! How a program begins, and how a thread of its own is begun.

use crate::arch::own::{self as arch, TrapPage};
use crate::buffer::{Buffer, IMAGE, MOST_CAPS};
use crate::cap::{self, Cap, Endpoint, Frame, Kernel, Notification};
use crate::clock::Clock;
use crate::ipc::{self, Incoming, Message};
use crate::memory::{Space, Untypeds};
use crate::record::{Given, Record};
use crate::slots::Slots;
use crate::window::Window;
use crate::Error;
use columen_abi::boot::{Info, Object, What};
use columen_abi::{Access, ObjectType, SlotAddr, Taking, PAGE_SIZE};
use core::sync::atomic::{AtomicBool, Ordering};

/// What the kernel gave the root task.
pub struct Boot {
    info: Info<'static>,
    gate: TrapPage,
    seed: Option<Object>,
}

impl Boot {
    /// The root task's, from the address its first instruction was
    /// given. Nothing if there is no boot information of this version
    /// or it names no trap page: nothing can be said then.
    ///
    /// # Safety
    /// `at` is the address the kernel handed this program's entry,
    /// and this is called once, there.
    pub unsafe fn take(at: u64) -> Option<Boot> {
        // SAFETY: by the contract.
        let info = unsafe { arch::information(at) }?;
        let page = object(&info, What::TrapPage)?.value;
        // SAFETY: the kernel mapped and registered this page for this
        // address space before the program began, with the call and a
        // return at its first byte, and nothing takes it back.
        let gate = unsafe { TrapPage::at(page) };
        Some(Boot {
            info,
            gate,
            seed: object(&info, What::Seed),
        })
    }

    /// What the kernel says.
    #[must_use]
    pub const fn info(&self) -> &Info<'static> {
        &self.info
    }

    /// The way into the kernel.
    #[must_use]
    pub const fn gate(&self) -> TrapPage {
        self.gate
    }

    /// The slot of the first capability that is this.
    #[must_use]
    pub fn slot(&self, what: What) -> Option<SlotAddr> {
        object(&self.info, what).map(|o| SlotAddr::root(o.slot))
    }

    /// The rate page's clock, where the kernel knows how often the
    /// time counter counts.
    #[must_use]
    pub fn clock(&self) -> Option<Clock<'static>> {
        let at = usize::try_from(object(&self.info, What::Rate)?.value).ok()?;
        // SAFETY: the kernel mapped the rate page there before the
        // program began; the program keeps it mapped.
        Some(unsafe { arch::clock_at(at) })
    }

    /// The random words the kernel drew for the root task, once: the
    /// page is overwritten and the capability to it, the only one,
    /// deleted, so the words are nowhere but in the answer.
    ///
    /// # Errors
    /// `EmptySlot` when they were taken or there are none; the
    /// kernel's for the deletion.
    pub fn seed<G: crate::Gate>(&mut self, k: &Kernel<'_, G>) -> Result<arch::Seed, Error> {
        let none = Error::Kernel(columen_abi::Error::EmptySlot);
        let page = self.seed.take().ok_or(none)?;
        let at = usize::try_from(page.value).map_err(|_| none)?;
        let root: Cap<cap::CNode> = Cap::at(self.slot(What::Root).ok_or(none)?);
        // SAFETY: the kernel mapped one page there to be read and
        // written, for this program alone, and `take` above lets this
        // be reached once, before the capability is deleted.
        let seed = unsafe { arch::take_seed(at) };
        crate::again(
            crate::memory::BUSY_TRIES,
            || root.delete(k, page.slot),
            || crate::ipc::yield_now(k),
        )?;
        Ok(seed)
    }
}

/// The first of the root task's capabilities that is this.
fn object(info: &Info<'_>, what: What) -> Option<Object> {
    info.entries::<Object>().find(|o| o.what() == Some(what))
}

/// Make a message buffer for the calling thread, `thread`, mapped at
/// `address` in its address space, `space`, where nothing is yet.
///
/// Nobody else gets the frame: its capability stays where it was put
/// and is not named in the answer. Should the program take it away
/// all the same, by its slot's number, what is read there after is a
/// fault and never other memory, unless it also maps something else
/// at `address`; it is not to.
///
/// # Errors
/// `BadArgument` for nought or an address that is no page's; as
/// [`Space::map`]. There is no buffer then.
///
/// # Safety
/// Every trap made through `k` goes into the kernel, and its answer
/// is the kernel's: when a `Map` says it is done, it is. `space` is
/// the address space this program runs in.
pub unsafe fn own_buffer<G: crate::Gate, const N: usize, const S: usize>(
    k: &Kernel<'_, G>,
    memory: &Untypeds<N>,
    slots: &mut Slots<S>,
    space: &mut Space,
    thread: Cap<cap::Thread>,
    address: u64,
) -> Result<Buffer<'static>, Error> {
    let bad = Error::Kernel(columen_abi::Error::BadArgument);
    let at = usize::try_from(address)
        .ok()
        .filter(|at| *at != 0 && at.checked_rem(4096) == Some(0))
        .ok_or(bad)?;
    let frame: Cap<cap::Frame> = memory.make(k, slots, 12)?;
    space.map(k, memory, slots, frame, address, Access::Write, None)?;
    thread.set_buffer(k, frame)?;
    // SAFETY: by the contract, a fresh frame of one page was just
    // mapped there to be read and written, at a page's address where nothing was (the
    // kernel refuses a second mapping), and is this thread's buffer
    // and nobody else's.
    Ok(unsafe { arch::buffer_at(at) })
}

/// What a thread that was begun ([`Begin`]) with the address of its
/// trap page and of its message buffer makes of the two.
///
/// # Safety
/// As [`TrapPage::at`] for `page` and [`arch::buffer_at`] for
/// `buffer`: whoever began this thread mapped them there for it.
#[must_use]
pub unsafe fn given(page: u64, buffer: u64) -> Option<(TrapPage, Buffer<'static>)> {
    let buffer = usize::try_from(buffer).ok()?;
    // SAFETY: by the contract.
    let gate = unsafe { TrapPage::at(page) };
    // SAFETY: by the contract.
    Some((gate, unsafe { arch::buffer_at(buffer) }))
}

/// Where a new thread begins.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Begin {
    /// The address of its first instruction, a function's of
    /// [`arch::Entry`]'s form.
    pub entry: u64,
    /// The end of its stack, a multiple of 16.
    pub stack_end: u64,
    /// What the function is called with.
    pub with: [u64; 2],
}

impl Begin {
    /// The thread's registers, for `Thread.WriteRegisters`, as this
    /// processor's are written (`arch::own::begin`). Nothing for a
    /// stack that does not end at a multiple of 16.
    #[must_use]
    pub fn registers(&self) -> Option<[u64; IMAGE]> {
        arch::begin(self.entry, self.stack_end, self.with)
    }
}

/// Where a thread runs next, in its registers (`arch::own::INSTRUCTION`).
pub const INSTRUCTION: usize = arch::INSTRUCTION;

/// What a cell has when it begins, from its start record.
pub struct Started {
    /// The record.
    pub record: Record<'static>,
    /// The way into the kernel.
    pub gate: TrapPage,
    /// Its first thread's message buffer.
    pub buffer: Buffer<'static>,
}

impl Started {
    /// A cell's, from the address its first instruction was given.
    /// Nothing if there is no record of this version there.
    ///
    /// # Safety
    /// `at` is the address whoever built the cell handed this
    /// program's entry, with a sealed page mapped there, and what a
    /// record in it says of the trap page, the buffer and the address
    /// space ([`Given::Space`]) is so; this is called once, there.
    #[must_use]
    pub unsafe fn take(at: u64) -> Option<Started> {
        // SAFETY: by the contract.
        let record = unsafe { arch::record(at) }?;
        // SAFETY: by the contract, the record says where they are.
        let (gate, buffer) = unsafe { given(record.trap_page(), record.buffer()) }?;
        Some(Started {
            record,
            gate,
            buffer,
        })
    }

    /// The program's own address space, for whoever asks first.
    /// Nothing for the next, or if the cell was not given it.
    #[must_use]
    pub fn own_space(&self) -> Option<OwnSpace<'_>> {
        static TAKEN: AtomicBool = AtomicBool::new(false);
        let (space, _) = self.record.given(Given::Space)?;
        if TAKEN.swap(true, Ordering::Relaxed) {
            return None;
        }
        Some(OwnSpace {
            started: self,
            space: Space::new(Cap::at(space)),
            next: MAPPED_AT,
        })
    }
}

/// Where a cell receives, and what it takes with a message there: the
/// supervisor's plan says so, and not the cell
/// (docs/spec/columen-supervisor.md §3).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Serving {
    /// To receive at, and nothing else.
    pub endpoint: Cap<Endpoint>,
    landing: [SlotAddr; MOST_CAPS],
    taking: Taking,
}

impl Serving {
    /// Where the record says that the cell receives, with empty slots
    /// for what it takes. Nothing if it says nothing of the kind or no
    /// slots are left.
    #[must_use]
    pub fn of_record<const S: usize>(record: &Record<'_>, slots: &mut Slots<S>) -> Option<Serving> {
        let (endpoint, taking) = record.given(Given::Serves)?;
        let taking = Taking::from_raw(taking)?;
        let mut landing = [endpoint; MOST_CAPS];
        for slot in landing.get_mut(..usize::from(taking.slots()))? {
            *slot = slots.take()?.1;
        }
        Some(Serving {
            endpoint: Cap::at(endpoint),
            landing,
            taking,
        })
    }

    /// Say so to the kernel: before the first receive, and again before
    /// the next after a call whose answer could hand something over,
    /// which uses the same words.
    ///
    /// # Errors
    /// None: there are as many slots as it takes.
    pub fn say(&self, buffer: Buffer<'_>) -> Result<(), Error> {
        let slots = self.landing.get(..usize::from(self.taking.slots()));
        buffer.take_into(slots.ok_or(Error::TooLong)?, self.taking)
    }

    /// Where the `n`th capability of a message is put.
    #[must_use]
    pub fn landing(&self, n: usize) -> Option<SlotAddr> {
        let slots = self.landing.get(..usize::from(self.taking.slots()))?;
        slots.get(n).copied()
    }
}

/// A name that a cell may call.
///
/// A call that ends with `PeerGone` had an instance that stopped before it
/// answered: whether it did what was asked is not known, and the next one
/// comes to the same name, so the call can be made again. `EmptySlot` says
/// that the name is taken away: nobody serves it any more, or not for this
/// cell.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Service {
    /// The way there.
    pub way: Cap<Endpoint>,
    /// How many counts of the time counter to wait for an answer at
    /// most: so long the cell stands in the queue while the service is
    /// started again.
    pub patience: u64,
}

/// The number that a [`Given::Service`] has for a service by this number
/// and so many counts of patience: they are above bit 32 in units of
/// `2^16`, and rounded up.
#[must_use]
pub fn service_number(number: u32, patience: u64) -> u64 {
    let units = patience.div_ceil(1 << 16).min(u64::from(u32::MAX));
    units << 32 | u64::from(number)
}

impl Service {
    /// The one the record knows by this number.
    #[must_use]
    pub fn of_record(record: &Record<'_>, number: u32) -> Option<Service> {
        let mut all = record.all(Given::Service);
        let (way, named) = all.find(|(_, named)| named & 0xffff_ffff == u64::from(number))?;
        Some(Service {
            way: Cap::at(way),
            patience: (named >> 32) << 16,
        })
    }
}

impl Service {
    /// Ask it, and wait for so long as it may take from `now` on. Of what the
    /// answer brings only a notification is taken, into the empty slot `into`
    /// if there is one.
    ///
    /// # Errors
    /// [`ipc::call`]'s, and [`Error::NoBuffer`].
    pub fn ask<G: crate::Gate>(
        self,
        k: &Kernel<'_, G>,
        (label, words): (u16, &[u64]),
        into: Option<SlotAddr>,
        now: u64,
    ) -> Result<Incoming, Error> {
        let buffer = k.buffer.ok_or(Error::NoBuffer)?;
        let (slots, kinds) = into.map_or((0, 0), |_| (1, 1 << ObjectType::Notification.raw()));
        let taking = Taking::new(slots, false, false, kinds).ok_or(Error::TooLong)?;
        buffer.take_into(into.as_slice(), taking)?;
        let message = Message {
            label,
            words,
            caps: &[],
        };
        let answer = ipc::call(k, self.way, &message, now.saturating_add(self.patience));
        // The slot is full now, or another's to use: no later message is to
        // name it.
        let nothing = Taking::new(0, false, false, 0).ok_or(Error::TooLong)?;
        buffer.take_into(&[], nothing)?;
        answer
    }
}

/// With whom a cell shares a piece of memory.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum With {
    /// The service that it knows by this number.
    Service(u32),
    /// Whoever calls by the badge of an instance of this entry
    /// ([`crate::badge::InstanceBadge::entry`]).
    Client(u32),
}

/// A piece of memory that a cell shares with one other, for as long as
/// both run: neither of them can take it back or seal it.
///
/// The other one may write there at any time. What lies there is so never
/// more than what somebody says: it is copied out first, and the copy is
/// looked at. What an instance before this one left is there still.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Shared {
    /// The frame.
    pub frame: Cap<Frame>,
    /// How many bytes it has, as a power of two.
    pub bits: u8,
}

/// Where the number says how large it is, and which of the two is meant.
const SHARED_BITS_AT: u32 = 32;
const OF_CLIENT: u64 = 1 << 40;

/// The number that a [`Given::Shared`] of `2^bits` bytes has.
#[must_use]
pub fn shared_number(with: With, bits: u8) -> u64 {
    let (who, of) = match with {
        With::Service(number) => (number, 0),
        With::Client(entry) => (entry, OF_CLIENT),
    };
    of | u64::from(bits) << SHARED_BITS_AT | u64::from(who)
}

impl Shared {
    /// Every one that the record says is shared with a client, and with
    /// which entry's.
    pub fn with_clients<'r>(record: &Record<'r>) -> impl Iterator<Item = (u32, Shared)> + 'r {
        record.all(Given::Shared).filter_map(|(slot, number)| {
            let [a, b, c, d, bits, ..] = number.to_le_bytes();
            let entry = u32::from_le_bytes([a, b, c, d]);
            let is = number == shared_number(With::Client(entry), bits);
            is.then_some((
                entry,
                Shared {
                    frame: Cap::at(slot),
                    bits,
                },
            ))
        })
    }

    /// The one that the record says is shared with that one.
    #[must_use]
    pub fn of_record(record: &Record<'_>, with: With) -> Option<Shared> {
        record.all(Given::Shared).find_map(|(slot, number)| {
            let bits = number.to_le_bytes()[4];
            (number == shared_number(with, bits)).then_some(Shared {
                frame: Cap::at(slot),
                bits,
            })
        })
    }
}

/// The bell of a client that listens to this service from its start: the plan's,
/// which outlives both. Nothing if that one doesn't.
#[must_use]
pub fn bell_of(record: &Record<'_>, client: u32) -> Option<Cap<Notification>> {
    let mut all = record.all(Given::Rings);
    let (its, _) = all.find(|(_, number)| *number == u64::from(client))?;
    Some(Cap::at(its))
}

/// Where a cell that writes frames for others has its window: beside
/// what whoever built it put there, and with nothing mapped.
pub const WINDOW_AT: u64 = 0x6006_0000;

/// Where a cell with its own address space maps frames that it keeps, and
/// where that ends: beyond the window, likewise.
pub const MAPPED_AT: u64 = 0x7000_0000;
/// See [`MAPPED_AT`].
const MAPPED_END: u64 = 0x8000_0000;
const _: () = assert!(WINDOW_AT + (1 << crate::window::WINDOW_BITS) <= MAPPED_AT);

/// The address space the program runs in. There is one of these in a
/// program at most, so there is one window at [`WINDOW_AT`].
pub struct OwnSpace<'a> {
    started: &'a Started,
    space: Space,
    /// Nothing is mapped from here up to [`MAPPED_END`].
    next: u64,
}

/// A frame that is mapped for the rest of the program: of memory, or of
/// a device's registers, whose words may be others each time.
#[derive(Clone, Copy, Debug)]
pub struct Mapped {
    at: usize,
    bytes: usize,
}

impl Mapped {
    /// The four bytes at `offset`. Nothing beyond the end, or if it is no
    /// multiple of four.
    #[must_use]
    pub fn read32(&self, offset: usize) -> Option<u32> {
        let at = self.inside(offset, 4)?;
        // SAFETY: `OwnSpace::map` alone makes one of these, for a frame it
        // mapped at `at`, a multiple of its size, at a place where nothing
        // else ever is. A frame that is shorter than was said ends the
        // cell by a fault, as does one that was taken back.
        Some(unsafe { arch::read_register(at) })
    }

    /// As [`Mapped::read32`], with two bytes.
    #[must_use]
    pub fn read16(&self, offset: usize) -> Option<u16> {
        let at = self.inside(offset, 2)?;
        // SAFETY: as in `read32`.
        Some(unsafe { arch::read_short_register(at) })
    }

    /// As [`Mapped::read32`], with one byte.
    #[must_use]
    pub fn read8(&self, offset: usize) -> Option<u8> {
        let at = self.inside(offset, 1)?;
        // SAFETY: as in `read32`.
        Some(unsafe { arch::read_byte_register(at) })
    }

    /// Write four bytes at `offset`. Nothing beyond the end, or if it is
    /// no multiple of four. The frame has to have been mapped to be
    /// written.
    pub fn write32(&self, offset: usize, word: u32) -> Option<()> {
        let at = self.inside(offset, 4)?;
        // SAFETY: as in `read32`; and to write where it was mapped to be
        // read ends the cell by a fault.
        unsafe { arch::write_register(at, word) };
        Some(())
    }

    /// As [`Mapped::write32`], with two bytes.
    pub fn write16(&self, offset: usize, word: u16) -> Option<()> {
        let at = self.inside(offset, 2)?;
        // SAFETY: as in `write32`.
        unsafe { arch::write_short_register(at, word) };
        Some(())
    }

    /// As [`Mapped::write32`], with one byte.
    pub fn write8(&self, offset: usize, byte: u8) -> Option<()> {
        let at = self.inside(offset, 1)?;
        // SAFETY: as in `write32`.
        unsafe { arch::write_byte_register(at, byte) };
        Some(())
    }

    /// Read as many bytes as `into` has, from `offset` on. Whoever shares the
    /// frame may write there meanwhile, so each two may be of another time.
    /// Nothing beyond the end: what `into` has then is no matter.
    pub fn read_bytes(&self, offset: usize, into: &mut [u8]) -> Option<()> {
        let end = offset.checked_add(into.len())?;
        let (mut at, mut rest) = (offset, into);
        while !rest.is_empty() {
            let size = step(at, end.saturating_sub(at));
            let (now, more) = core::mem::take(&mut rest).split_at_mut_checked(size)?;
            match now {
                [a, b, c, d] => [*a, *b, *c, *d] = self.read32(at)?.to_ne_bytes(),
                [a, b] => [*a, *b] = self.read16(at)?.to_ne_bytes(),
                [a] => *a = self.read8(at)?,
                _ => return None,
            }
            at = at.checked_add(size)?;
            rest = more;
        }
        Some(())
    }

    /// Write these from `offset` on. Nothing beyond the end, up to which
    /// something may have been written then. As [`Mapped::write32`].
    pub fn write_bytes(&self, offset: usize, bytes: &[u8]) -> Option<()> {
        let end = offset.checked_add(bytes.len())?;
        let (mut at, mut rest) = (offset, bytes);
        while !rest.is_empty() {
            let size = step(at, end.saturating_sub(at));
            let (now, more) = rest.split_at_checked(size)?;
            match now {
                [a, b, c, d] => self.write32(at, u32::from_ne_bytes([*a, *b, *c, *d]))?,
                [a, b] => self.write16(at, u16::from_ne_bytes([*a, *b]))?,
                [a] => self.write8(at, *a)?,
                _ => return None,
            }
            at = at.checked_add(size)?;
            rest = more;
        }
        Some(())
    }

    /// Copy so many bytes from `offset` to the other's `to`. As
    /// [`Mapped::read_bytes`] and [`Mapped::write_bytes`].
    pub fn copy(&self, offset: usize, other: &Mapped, to: usize, bytes: usize) -> Option<()> {
        let end = offset.checked_add(bytes)?;
        let (mut at, mut to) = (offset, to);
        while at < end {
            // Both are multiples of it.
            let size = step(at | to, end.saturating_sub(at));
            match size {
                4 => other.write32(to, self.read32(at)?)?,
                2 => other.write16(to, self.read16(at)?)?,
                _ => other.write8(to, self.read8(at)?)?,
            }
            at = at.checked_add(size)?;
            to = to.checked_add(size)?;
        }
        Some(())
    }

    /// The address of `offset`, if it is a multiple of `bytes` and all of
    /// them lie in the frame.
    fn inside(&self, offset: usize, bytes: usize) -> Option<usize> {
        let end = offset.checked_add(bytes)?;
        let whole = offset.checked_rem(bytes) == Some(0) && end <= self.bytes;
        whole.then(|| self.at.checked_add(offset))?
    }
}

/// How many bytes to move at once from `at` with so many `left`: four, two
/// or one.
fn step(at: usize, left: usize) -> usize {
    let fits = |size: &usize| at.checked_rem(*size) == Some(0) && left >= *size;
    [4, 2].into_iter().find(fits).unwrap_or(1)
}

impl OwnSpace<'_> {
    /// Map a frame of `2^bits` bytes, less than 2 MiB, for the rest of the
    /// program. Tables that are missing are made from `memory` into
    /// `slots`.
    ///
    /// # Errors
    /// `NoMemory` if there is no room left for it, `BadArgument` for a
    /// size no frame has; as [`Space::map`].
    pub fn map<const N: usize, const S: usize>(
        &mut self,
        memory: &Untypeds<N>,
        slots: &mut Slots<S>,
        frame: Cap<Frame>,
        bits: u8,
        access: Access,
    ) -> Result<Mapped, Error> {
        let bad = Error::Kernel(columen_abi::Error::BadArgument);
        let full = Error::Kernel(columen_abi::Error::NoMemory);
        if !(PAGE_SIZE.trailing_zeros()..21).contains(&u32::from(bits)) {
            return Err(bad);
        }
        let size = 1u64.checked_shl(bits.into()).ok_or(bad)?;
        let at = self.next.checked_next_multiple_of(size).ok_or(full)?;
        let end = at.checked_add(size).filter(|end| *end <= MAPPED_END);
        // Whatever comes of it, nothing else is mapped there.
        self.next = end.ok_or(full)?;
        let k = Kernel::new(&self.started.gate).with(self.started.buffer);
        self.space.map(&k, memory, slots, frame, at, access, None)?;
        Ok(Mapped {
            at: usize::try_from(at).map_err(|_| bad)?,
            bytes: usize::try_from(size).map_err(|_| bad)?,
        })
    }

    /// The window. The tables on the way to it, if any are missing,
    /// are made from `memory` into `slots`.
    #[must_use]
    pub fn window<'w, const N: usize, const S: usize>(
        &'w mut self,
        memory: &'w Untypeds<N>,
        slots: &'w mut Slots<S>,
    ) -> Option<Window<'w, TrapPage, N, S>> {
        let k = Kernel::new(&self.started.gate).with(self.started.buffer);
        // SAFETY: the gate and the address space are this cell's own,
        // by the contract of `Started::take`. Nothing is mapped at
        // `WINDOW_AT` when the cell begins (`Given::Space`), a cell
        // with this has no other use for it, and the borrow of the
        // only `OwnSpace` lets one window be there at a time.
        unsafe { Window::over(k, WINDOW_AT, &mut self.space, memory, slots) }
    }
}

/// A cell's entry: `_start`, which reads the start record and calls
/// `$main(Started) -> !`, or stops if there is none.
#[macro_export]
macro_rules! cell_entry {
    ($main:path) => {
        /// The cell's first thread begins here, with the address of
        /// its start record.
        // The C convention of the processor (`arch::own::Entry`'s):
        // `at` in its first argument's register, `rdi` or `x0`.
        // SAFETY: the name is the one the linker script names as the
        // entry, and no other symbol of the program has it.
        #[unsafe(no_mangle)]
        pub extern "C" fn _start(at: u64) -> ! {
            // SAFETY: this is the program's entry, which runs once,
            // and `at` is what whoever built the cell handed it.
            let started = unsafe { $crate::start::Started::take(at) };
            match started {
                Some(started) => $main(started),
                None => $crate::arch::own::stop(),
            }
        }
    };
}

/// The root task's entry: `_start`, which reads the boot information
/// and calls `$main(Boot) -> !`, or stops if there is none.
#[macro_export]
macro_rules! root_entry {
    ($main:path) => {
        /// The kernel enters here, with the address of the boot
        /// information.
        // The C convention of the processor (`arch::own::Entry`'s):
        // `at` in its first argument's register, `rdi` or `x0`.
        // SAFETY: the name is the one the linker script names as the
        // entry, and no other symbol of the program has it.
        #[unsafe(no_mangle)]
        pub extern "C" fn _start(at: u64) -> ! {
            // SAFETY: this is the program's entry, which runs once,
            // and `at` is what the kernel handed it.
            let boot = unsafe { $crate::start::Boot::take(at) };
            match boot {
                Some(boot) => $main(boot),
                None => $crate::arch::own::stop(),
            }
        }
    };
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects
    )]
    use super::Mapped;

    /// Each place and length, against a plain copy, and nothing beside it.
    #[test]
    fn bytes_go_as_they_are() {
        const N: usize = 24;
        let first: [u8; N] = core::array::from_fn(|n| u8::try_from(n + 1).unwrap());
        for offset in 0..=N {
            for to in 0..=N {
                for length in 0..=N + 1 {
                    let [mut one, mut two] = [[0u32; N / 4]; 2];
                    let mapped = |words: &mut [u32; N / 4]| Mapped {
                        at: words.as_mut_ptr().expose_provenance(),
                        bytes: N,
                    };
                    let (a, b) = (mapped(&mut one), mapped(&mut two));
                    a.write_bytes(0, &first).unwrap();
                    let fits = offset + length <= N && to + length <= N;
                    assert_eq!(a.copy(offset, &b, to, length).is_some(), fits);
                    if !fits {
                        continue;
                    }
                    let mut all = [0; N];
                    b.read_bytes(0, &mut all).unwrap();
                    let mut must = [0; N];
                    must[to..to + length].copy_from_slice(&first[offset..offset + length]);
                    assert_eq!(all, must);
                    let mut some = [0; N];
                    b.read_bytes(to, &mut some[..length]).unwrap();
                    assert_eq!(some[..length], first[offset..offset + length]);
                    // To where it came from, over what was there.
                    b.write_bytes(offset, &some[..length]).unwrap();
                    b.read_bytes(0, &mut all).unwrap();
                    must[offset..offset + length].copy_from_slice(&some[..length]);
                    assert_eq!(all, must);
                }
            }
        }
    }
}
