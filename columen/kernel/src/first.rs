//! The first cell: the root task, built by the kernel's own calls
//! (hardware layer design §5b, H3-6 and H3-7).
//!
//! Everything here is done as a holder of the root CNode would do
//! it: `Retype`, `MapTable`, `Seal`, `Endorse`, `Map`, `SetTrapPage`,
//! `SetSpace`, `SetRoot`, `WriteRegisters`, `Configure`,
//! `BindSchedContext`, `Resume`. So the first cell is under every
//! rule a later one is under: nothing is run that was not sealed and
//! vouched for, nothing is both written and run, the page of trap
//! stubs is registered by the same call. One thing no caller can do:
//! the bytes of the image are written into frames that nothing has
//! mapped yet, by the one-time right the kernel proper gives for it
//! ([`columen_core::First`]), which is dropped when this is done.
//!
//! The address space, lowest first:
//!
//! - the image, where its file says, from [`IMAGE_LOW`] up to
//!   [`IMAGE_HIGH`];
//! - the page of trap stubs at [`TRAP_PAGE`], to be run;
//! - a page of random words at [`SEED`], to be read and written, in
//!   a frame that is not sealed and has this one capability: the
//!   root task takes the words, overwrites them and deletes it;
//! - the rate page at [`RATE`], the kernel's own and to be read,
//!   where the kernel knows how often the time counter counts;
//! - the boot information at [`INFO`], sealed and to be read;
//! - the stack below [`STACK_TOP`], with nothing mapped under it.
//!
//! Which registers the thread begins with and what the page of trap
//! stubs holds is the architecture's ([`crate::user`]); the rest is
//! the same on each.
//!
//! No address is drawn at random: the root task is one program,
//! started once, and what it starts it places itself.

use crate::call::Enters;
use crate::handed::{Sends, MOST_LISTED};
use crate::user::Registers;
use crate::Told;
use columen_abi::boot::{Contents, Function, Group, Header as InfoHeader, Object, What};
use columen_abi::{Access, ObjectType};
use columen_core::{
    First, Header, Kernel, Mem, Progress, SlotName, Stop, MOST_LEVEL, ROOT_CNODE_INDEX,
};
use columen_hal::acpi::Bytes;
use columen_hal::elf::{self, File, Image, Segment, Use};
use columen_hal::ram::{Firmware, Ram, Words};
use core::marker::PhantomData;

/// A page, on every architecture (four levels of tables of 4 KiB).
const PAGE: u64 = 4096;
const _: () = assert!(PAGE == columen_hal::x86_64::paging::PAGE);
const _: () = assert!(PAGE == columen_hal::aarch64::tables::PAGE);

/// Where the image may begin.
pub const IMAGE_LOW: u64 = 0x20_0000;
/// Where it must have ended.
pub const IMAGE_HIGH: u64 = 0x4000_0000;
/// Where the page of trap stubs is.
pub const TRAP_PAGE: u64 = 0x4000_0000;
/// Where the page of random words is.
pub const SEED: u64 = 0x4000_2000;
/// Where the rate page is.
pub const RATE: u64 = 0x4003_e000;
/// Where the boot information is.
pub const INFO: u64 = 0x4004_0000;
/// The most the boot information takes, as a power of two of bytes.
pub const INFO_MOST_BITS: u8 = 18;
/// The stack's size as a power of two: one frame.
pub const STACK_BITS: u8 = 16;
/// Where the stack begins.
pub const STACK: u64 = 0x4010_0000;
/// Where it ends.
pub const STACK_TOP: u64 = STACK + (1 << STACK_BITS);
/// The largest frame the image is put in, as a power of two: below
/// the size that is mapped by a table's entry, so that every frame
/// goes into a last table.
pub const IMAGE_FRAME_BITS: u8 = 20;
/// The most capabilities the first cell is made of.
pub const MOST_OBJECTS: usize = 96;
/// The most page tables it has.
const MOST_TABLES: usize = 16;
/// How much of the address space one last table stands for.
const TABLE_SPAN: u64 = 1 << 21;
/// How many steps a call that works in steps is given.
const BUDGET: u32 = 1 << 16;

const _: () = assert!(TRAP_PAGE == IMAGE_HIGH && SEED > TRAP_PAGE + PAGE);
const _: () = assert!(RATE >= SEED + 2 * PAGE);
const _: () = assert!(INFO >= RATE + 2 * PAGE && INFO.is_multiple_of(1 << INFO_MOST_BITS));
const _: () = assert!(STACK >= INFO + (1 << INFO_MOST_BITS) + PAGE);
const _: () = assert!(STACK.is_multiple_of(1 << STACK_BITS) && STACK_TOP <= TRAP_PAGE + (2 << 20));

/// A call the kernel made for the first cell.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Step {
    /// `Retype`, of this kind.
    Retype(ObjectType),
    /// `MapTable`.
    MapTable,
    /// A word written into a frame.
    Write,
    /// `Seal`.
    Seal,
    /// `Endorse`.
    Endorse,
    /// `Map`.
    Map,
    /// `SetTrapPage`.
    SetTrapPage,
    /// `SetSpace`.
    SetSpace,
    /// `SetRoot`.
    SetRoot,
    /// `WriteRegisters`.
    WriteRegisters,
    /// `Configure` of the SchedControl.
    Configure,
    /// `SetPriority` of the SchedControl.
    SetPriority,
    /// `BindSchedContext`.
    Bind,
    /// `Resume`.
    Resume,
}

/// Why there is no first cell. `R` is why the hardware layer refused
/// registers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refused<R> {
    /// The loader carried no file.
    NoFile,
    /// The right to build the first cell was given out before.
    NotFirst,
    /// The file is no image of a root task.
    Image(elf::Error),
    /// The file could not be read where it said it had bytes.
    File,
    /// The root CNode has no slot left.
    Slots,
    /// More capabilities or tables than there is room to list.
    Objects,
    /// No block of memory.
    Memory,
    /// The boot information does not fit.
    Info,
    /// A call was refused.
    Call(Step, Stop),
    /// The registers the thread was to start with are none a thread
    /// may have.
    Registers(R),
}

/// The first cell, made and able to run.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cell {
    /// Its thread.
    pub thread: Header,
    /// Where it begins to run.
    pub entry: u64,
    /// The part of its image that is run and holds the entry: from
    /// the first address up to the second. Empty if no part does.
    pub code: (u64, u64),
    /// How many capabilities were made for it.
    pub objects: usize,
    /// How many words the boot information has.
    pub info_words: u64,
    /// Which block of memory it was made from: its slot.
    pub from: u32,
}

/// What a machine `H` refuses registers with.
pub type RefusedBy<H> = Refused<<<H as Enters>::Registers as Registers>::Refused>;

struct Building<'a, M: Mem, R> {
    refuses: PhantomData<R>,
    k: &'a mut Kernel<M>,
    first: First,
    root: Header,
    next: u32,
    end: u32,
    untyped: SlotName,
    space: SlotName,
    grant: SlotName,
    tables: [(u8, u64); MOST_TABLES],
    table_count: usize,
    objects: [Object; MOST_OBJECTS],
    object_count: usize,
}

/// How much of the address space one entry of a table of `level`
/// stands for, as a power of two: the last table's entries are pages.
fn entry_bits(level: u8) -> u32 {
    let above = 4u32.saturating_sub(u32::from(level));
    above.saturating_mul(9).saturating_add(12)
}

/// A place for every group the listed functions can be in: one each.
pub const NO_GROUPS: [Group; MOST_LISTED] = [Group {
    number: 0,
    entries: 0,
    lines: 0,
    first: 0,
    address: 0,
}; MOST_LISTED];

/// How each group of `functions` sends its interrupts, once for each
/// group, and how many there are. `None` if `groups` has no place for
/// one: none is left out without a word.
pub fn groups_of(functions: &[Function], sends: Sends, groups: &mut [Group]) -> Option<usize> {
    let mut count = 0usize;
    for number in functions.iter().filter_map(|f| f.group) {
        let Some(group) = sends.of(number) else {
            continue;
        };
        if !groups.get(..count)?.contains(&group) {
            *groups.get_mut(count)? = group;
            count = count.checked_add(1)?;
        }
    }
    Some(count)
}

fn call<T, R>(step: Step, r: Result<T, Stop>) -> Result<T, Refused<R>> {
    r.map_err(|stop| Refused::Call(step, stop))
}

impl<M: Mem, R> Building<'_, M, R> {
    fn name(&self, index: u32) -> SlotName {
        SlotName {
            cnode: self.root,
            index,
        }
    }

    /// The next empty slot of the root CNode.
    fn slot(&mut self) -> Result<SlotName, Refused<R>> {
        if self.next >= self.end {
            return Err(Refused::Slots);
        }
        let name = self.name(self.next);
        self.next = self.next.saturating_add(1);
        Ok(name)
    }

    /// Say of a capability what it is.
    fn note(&mut self, what: What, slot: SlotName, value: u64) -> Result<(), Refused<R>> {
        let place = self
            .objects
            .get_mut(self.object_count)
            .ok_or(Refused::Objects)?;
        *place = Object {
            what: what.raw(),
            slot: slot.index,
            value,
        };
        self.object_count = self.object_count.saturating_add(1);
        Ok(())
    }

    /// A new object in a new slot.
    fn make(&mut self, kind: ObjectType, bits: u8) -> Result<SlotName, Refused<R>> {
        let slot = self.slot()?;
        // The kernel zeroes a step a call, here as for anyone. Each
        // call that is to be made again zeroed a whole step more of the
        // memory, so this ends.
        loop {
            let made = call(
                Step::Retype(kind),
                self.k.retype(self.untyped, kind, bits, &[slot]),
            )?;
            if made == Progress::Done {
                return Ok(slot);
            }
        }
    }

    /// The tables down to the one that pages at `vaddr` go into,
    /// each made the first time an address needs it.
    fn tables_for(&mut self, vaddr: u64) -> Result<(), Refused<R>> {
        for level in 1..=4u8 {
            // The top table stands for everything; a table below it
            // for one entry of the table above.
            let covers = match level {
                1 => 0,
                _ => {
                    let bits = entry_bits(level.saturating_sub(1));
                    vaddr
                        .checked_shr(bits)
                        .unwrap_or(0)
                        .checked_shl(bits)
                        .unwrap_or(0)
                }
            };
            let known = self.tables.get(..self.table_count).unwrap_or(&[]);
            if known.contains(&(level, covers)) {
                continue;
            }
            let table = self.make(ObjectType::PageTable, 0)?;
            call(
                Step::MapTable,
                self.k.map_table(table, self.space, covers, level),
            )?;
            *self
                .tables
                .get_mut(self.table_count)
                .ok_or(Refused::Objects)? = (level, covers);
            self.table_count = self.table_count.saturating_add(1);
            self.note(What::PageTable, table, covers | u64::from(level))?;
        }
        Ok(())
    }

    /// A new frame of `2^bits` bytes for `vaddr`, with the tables it
    /// will be mapped through. It is all zero and nothing has it
    /// mapped.
    fn new_frame(&mut self, bits: u8, vaddr: u64) -> Result<SlotName, Refused<R>> {
        let bytes = 1u64.checked_shl(u32::from(bits)).ok_or(Refused::Objects)?;
        let end = vaddr.saturating_add(bytes);
        let mut page = vaddr;
        while page < end {
            self.tables_for(page)?;
            page = (page | (TABLE_SPAN - 1)).saturating_add(1);
        }
        self.make(ObjectType::Frame, bits)
    }

    /// Map a frame that has its words at `vaddr` for `to`. What is
    /// run or only read is sealed first, and what is run is vouched
    /// for by a ticket of its own.
    fn finish(
        &mut self,
        frame: SlotName,
        vaddr: u64,
        to: Use,
        what: What,
    ) -> Result<(), Refused<R>> {
        let access = match to {
            Use::Write => Access::Write,
            Use::Read => Access::Read,
            Use::Run => Access::Exec,
        };
        if to != Use::Write {
            call(Step::Seal, self.k.seal(frame))?;
        }
        let ticket = match to {
            Use::Run => {
                let ticket = self.slot()?;
                call(Step::Endorse, self.k.endorse(frame, self.grant, ticket))?;
                self.note(What::Ticket, ticket, u64::from(frame.index))?;
                Some(ticket)
            }
            Use::Read | Use::Write => None,
        };
        call(
            Step::Map,
            self.k.map(frame, self.space, vaddr, access, ticket),
        )?;
        let value = match what {
            What::Image => vaddr | u64::from(access.raw()),
            _ => vaddr,
        };
        self.note(what, frame, value)
    }

    /// A frame of `2^bits` bytes with the words `word` gives, mapped
    /// at `vaddr` for `to`.
    fn frame(
        &mut self,
        bits: u8,
        vaddr: u64,
        to: Use,
        what: What,
        mut word: impl FnMut(u64) -> Result<u64, Refused<R>>,
    ) -> Result<SlotName, Refused<R>> {
        let frame = self.new_frame(bits, vaddr)?;
        let bytes = 1u64.checked_shl(u32::from(bits)).ok_or(Refused::Objects)?;
        for i in 0..bytes >> 3 {
            // A new frame is zero: only the other words are written.
            match word(i)? {
                0 => {}
                value => call(
                    Step::Write,
                    self.k.write_frame(&self.first, frame, i, value),
                )?,
            }
        }
        self.finish(frame, vaddr, to, what)?;
        Ok(frame)
    }

    /// The frames of one segment of the image: each as large as its
    /// place and what is left allow, so that a segment takes few
    /// slots.
    fn segment<F: File + ?Sized>(&mut self, file: &F, s: Segment) -> Result<(), Refused<R>> {
        let end = s.at.saturating_add(s.pages().saturating_mul(PAGE));
        let filled = u64::try_from(s.filled).map_err(|_| Refused::File)?;
        let mut at = s.at;
        while at < end {
            let left = end.saturating_sub(at);
            let fits = left.checked_ilog2().unwrap_or(12);
            let bits = at
                .trailing_zeros()
                .min(fits)
                .min(u32::from(IMAGE_FRAME_BITS));
            let bits = u8::try_from(bits).map_err(|_| Refused::Objects)?;
            let before = at.saturating_sub(s.at);
            self.frame(bits, at, s.to, What::Image, |i| {
                // The word's place in the segment; bytes beyond what
                // the file fills are zero.
                let place = before.saturating_add(i.saturating_mul(8));
                let have = filled.saturating_sub(place).min(8);
                let mut found = [0u8; 8];
                if have != 0 {
                    let from = usize::try_from(place)
                        .ok()
                        .and_then(|p| p.checked_add(s.offset))
                        .ok_or(Refused::File)?;
                    let have = usize::try_from(have).map_err(|_| Refused::File)?;
                    let into = found.get_mut(..have).ok_or(Refused::File)?;
                    file.read(from, into).ok_or(Refused::File)?;
                }
                Ok(u64::from_le_bytes(found))
            })?;
            at = at.saturating_add(1u64.checked_shl(u32::from(bits)).unwrap_or(u64::MAX));
        }
        Ok(())
    }
}

/// Which block the first cell is made from: the smallest that has
/// twice the room, so that the large ones stay whole; its place in
/// the list.
fn block(told: &Told, need: u64) -> Option<usize> {
    let blocks = told.memory.get(..told.memory_count)?;
    let room = need.checked_mul(2)?.max(1 << 22);
    blocks
        .iter()
        .enumerate()
        .filter(|(_, b)| {
            1u64.checked_shl(u32::from(b.bits))
                .is_some_and(|s| s >= room)
        })
        .min_by_key(|(_, b)| b.bits)
        .map(|(n, _)| n)
        .or((!blocks.is_empty()).then_some(0))
}

/// `Thread.WriteRegisters` as a caller is answered: the registers
/// are made a thread's first (the hardware layer's `clean`), and
/// values no thread may have are refused here, to whoever gave them,
/// with nothing written. The way out of the kernel checks again and
/// stops the machine: by then it should not be possible.
///
/// # Errors
/// What the kernel proper refuses with, as the outer error; the
/// value refused, as the inner one, for which the caller's answer is
/// `BadArgument`.
pub fn write_registers<M: Mem, H: Enters>(
    k: &mut Kernel<M>,
    hw: &mut H,
    thread: SlotName,
    given: &H::Registers,
) -> Result<Result<(), <H::Registers as Registers>::Refused>, Stop> {
    let cleaned = match given.clean(hw.able()) {
        Ok(cleaned) => cleaned,
        Err(refused) => return Ok(Err(refused)),
    };
    k.write_registers(hw, thread, cleaned.image().as_ref())?;
    Ok(Ok(()))
}

/// Build the first cell from the image in `file`. The thread is left
/// resumed, with time on `core`, in that core's queue of ready
/// threads: the core runs it when it next looks there.
///
/// # Errors
/// [`Refused`]. What was made until then stays in the root CNode:
/// the boot stops there.
pub fn build<M: Mem, F: File + ?Sized, H: Enters>(
    k: &mut Kernel<M>,
    hw: &mut H,
    root: Header,
    told: &Told,
    seed: [u64; 4],
    file: &F,
    core: u32,
) -> Result<Cell, RefusedBy<H>> {
    let image = Image::read_for(
        <H::Registers as Registers>::MACHINE,
        file,
        IMAGE_LOW,
        IMAGE_HIGH,
    )
    .map_err(Refused::Image)?;
    let first = k.first_cell().ok_or(Refused::NotFirst)?;
    // What it will take, roughly: the image, the stack, the boot
    // information at its largest, and a megabyte for the rest.
    let need = image
        .segments()
        .fold(0u64, |n, s| {
            n.saturating_add(s.pages().saturating_mul(PAGE))
        })
        .saturating_add(1 << STACK_BITS)
        .saturating_add(1 << INFO_MOST_BITS)
        .saturating_add(1 << 20);
    let from = block(told, need).ok_or(Refused::Memory)?;
    let from = told.memory.get(from).ok_or(Refused::Memory)?.slot;
    let name = |index: u32| SlotName { cnode: root, index };
    let [sched_control, iommu_control, exec_grant, irq_control] = told.controls;
    let mut b = Building {
        refuses: PhantomData::<<H::Registers as Registers>::Refused>,
        k,
        first,
        root,
        next: told.free_slots.0,
        end: told.free_slots.1,
        untyped: name(from),
        // Named properly once it is made, two lines on.
        space: name(0),
        grant: name(exec_grant),
        tables: [(0, 0); MOST_TABLES],
        table_count: 0,
        objects: [Object {
            what: 0,
            slot: 0,
            value: 0,
        }; MOST_OBJECTS],
        object_count: 0,
    };
    b.note(What::Root, name(ROOT_CNODE_INDEX), 0)?;
    b.note(What::SchedControl, name(sched_control), 0)?;
    b.note(What::IommuControl, name(iommu_control), 0)?;
    b.note(What::ExecGrant, name(exec_grant), 0)?;
    b.note(What::IrqControl, name(irq_control), 0)?;
    if let Some(ports) = told.io_ports {
        b.note(What::IoPorts, name(ports), 0)?;
    }
    b.space = b.make(ObjectType::AddressSpace, 0)?;
    b.note(What::Space, b.space, 0)?;

    // The image.
    for s in image.segments() {
        b.segment(file, s)?;
    }
    // The page of trap stubs, like any page that is run, and then
    // registered: a trap from anywhere else is a fault.
    let stubs = b.frame(12, TRAP_PAGE, Use::Run, What::TrapPage, |i| {
        Ok(H::Registers::trap_page_word(i))
    })?;
    call(Step::SetTrapPage, b.k.set_trap_page(b.space, stubs, None))?;
    // The random words: not sealed, so that they can be overwritten.
    b.frame(12, SEED, Use::Write, What::Seed, |i| {
        Ok(usize::try_from(i)
            .ok()
            .and_then(|i| seed.get(i))
            .copied()
            .unwrap_or(0))
    })?;
    b.frame(STACK_BITS, STACK, Use::Write, What::Stack, |_| Ok(0))?;
    // The rate page: what turns the time counter's count into
    // nanoseconds (kernel design §8.1). The kernel's own frame, made
    // at boot of no untyped object, which the kernel alone writes
    // and a capability maps to be read and in no other way (review
    // finding C-T-10). A counter whose rate is not known has no
    // page: the root task finds none in its list.
    if let Some(index) = told.rate {
        let page = name(index);
        call(Step::Map, b.k.map(page, b.space, RATE, Access::Read, None))?;
        b.note(What::Rate, page, RATE)?;
    }

    // The thread.
    let thread = b.make(ObjectType::Thread, 0)?;
    b.note(What::Thread, thread, 0)?;
    let sched = b.make(ObjectType::SchedContext, 0)?;
    b.note(What::Sched, sched, 0)?;
    call(Step::SetSpace, b.k.set_space(thread, b.space))?;
    match call(
        Step::SetRoot,
        b.k.set_root(thread, name(ROOT_CNODE_INDEX), BUDGET),
    )? {
        Progress::Done => {}
        // A new thread has no earlier root to destroy.
        Progress::Preempted => {
            return Err(Refused::Call(
                Step::SetRoot,
                Stop::Refused(columen_abi::Error::Preempted),
            ))
        }
    }
    // It begins at the image's entry, on its stack as a function
    // that was called finds it, with the address of the boot
    // information as its argument.
    let start = H::Registers::begin(image.entry, STACK_TOP, INFO);
    match write_registers(b.k, hw, thread, &start) {
        Ok(Ok(())) => {}
        Ok(Err(refused)) => return Err(Refused::Registers(refused)),
        Err(stop) => return Err(Refused::Call(Step::WriteRegisters, stop)),
    }
    call(
        Step::Configure,
        b.k.configure_sched_on(name(sched_control), sched, true, core),
    )?;
    // The lowest level, and every level is its to give.
    call(
        Step::SetPriority,
        b.k.set_sched_priority(name(sched_control), sched, 0, MOST_LEVEL),
    )?;
    call(Step::Bind, b.k.bind_sched(thread, sched))?;

    // The boot information, last: it lists every capability made
    // here, its own included, and every slot still empty.
    let info_slot = b.name(b.next);
    b.note(What::Info, info_slot, INFO)?;
    let header = InfoHeader {
        root_slot_bits: crate::ROOT_SLOT_BITS,
        boot_core: 0,
        free_first: b.next.saturating_add(1),
        free_end: b.end,
        time_hz: told.time_hz,
        lost: told.lost,
    };
    let objects = b.objects;
    let functions = told
        .functions
        .get(..told.function_count)
        .ok_or(Refused::Info)?;
    let mut groups = NO_GROUPS;
    let group_count = groups_of(functions, told.sends, &mut groups).ok_or(Refused::Info)?;
    let contents = Contents {
        header,
        memory: told.memory.get(..told.memory_count).ok_or(Refused::Info)?,
        devices: told.devices.get(..told.device_count).ok_or(Refused::Info)?,
        config: told.config.get(..told.config_count).ok_or(Refused::Info)?,
        processors: told
            .processors
            .get(..told.processor_count)
            .ok_or(Refused::Info)?,
        taken: told.taken.get(..told.taken_count).ok_or(Refused::Info)?,
        objects: objects.get(..b.object_count).ok_or(Refused::Info)?,
        firmware: &[],
        functions,
        groups: groups.get(..group_count).ok_or(Refused::Info)?,
    };
    let info_words = contents.words().ok_or(Refused::Info)?;
    let bits = info_words
        .checked_mul(8)
        .and_then(u64::checked_next_power_of_two)
        .map_or(u32::MAX, u64::trailing_zeros)
        .max(12);
    let bits = u8::try_from(bits)
        .ok()
        .filter(|bits| *bits <= INFO_MOST_BITS)
        .ok_or(Refused::Info)?;
    // The words go into the frame as the layout gives them. Its
    // tables are there already (the page of trap stubs is under the
    // same one), so the frame takes the one slot the list names.
    let frame = b.new_frame(bits, INFO)?;
    if frame != info_slot {
        return Err(Refused::Info);
    }
    let mut refused = None;
    let wrote = contents.write(|at, word| {
        if word == 0 {
            return Some(());
        }
        b.k.write_frame(&b.first, frame, at, word)
            .map_err(|stop| refused = Some(stop))
            .ok()
    });
    if let Some(stop) = refused {
        return Err(Refused::Call(Step::Write, stop));
    }
    if wrote != Some(info_words) {
        return Err(Refused::Info);
    }
    // Sealed and to be read: the root task may hand it on.
    let listed = b.object_count;
    b.finish(frame, INFO, Use::Read, What::Info)?;
    // `finish` listed it again; the list in the frame has it once.
    b.object_count = listed;
    call(Step::Resume, b.k.resume(thread))?;
    let at = call(Step::Resume, b.k.slot(thread))?;
    let thread_object = call(Step::Resume, b.k.cap(at).map_err(Stop::from))?
        .ok_or(Refused::Objects)?
        .object;
    let code = image
        .segments()
        .filter(|s| s.to == Use::Run)
        .map(|s| (s.at, s.at.saturating_add(s.bytes)))
        .find(|(low, high)| (*low..*high).contains(&image.entry))
        .unwrap_or((0, 0));
    Ok(Cell {
        thread: thread_object,
        entry: image.entry,
        code,
        objects: b.object_count,
        info_words,
        from,
    })
    // The right to write into frames ends here, with `b`.
}

/// A file that lies in physical memory, as the loader left it.
#[derive(Clone, Copy, Debug)]
pub struct Carried<'a, B> {
    memory: &'a B,
    base: u64,
    bytes: usize,
}

impl<'a, B: Bytes> Carried<'a, B> {
    /// The file of `bytes` bytes at `base`. Nothing if that is more
    /// than this machine can count.
    pub fn new(memory: &'a B, base: u64, bytes: u64) -> Option<Self> {
        Some(Carried {
            memory,
            base,
            bytes: usize::try_from(bytes).ok()?,
        })
    }
}

impl<B: Bytes> File for Carried<'_, B> {
    fn bytes(&self) -> usize {
        self.bytes
    }
    fn read(&self, at: usize, into: &mut [u8]) -> Option<()> {
        let end = at.checked_add(into.len())?;
        if end > self.bytes {
            return None;
        }
        let place = self.base.checked_add(u64::try_from(at).ok()?)?;
        self.memory.read(place, into).ok()
    }
}

/// What of a boot the first cell is built from, whichever
/// architecture's it is.
#[derive(Debug)]
pub struct Boot<'a, W: Words> {
    /// The kernel.
    pub kernel: &'a mut Kernel<Ram<W>>,
    /// The root task's CNode.
    pub root: Header,
    /// Its random words, which are taken from here.
    pub seed: &'a mut [u64; 4],
    /// What it is told.
    pub told: &'a Told,
    /// The core it begins on.
    pub core: u32,
}

/// Build the first cell of a boot from the file the loader carried,
/// read through `words`, which reach `direct` bytes of memory. The
/// random words go into the cell and are no longer in what the boot
/// left.
///
/// # Errors
/// [`Refused`].
pub fn build_from<'a, W: Words + 'a, H: Enters>(
    booted: impl Into<Boot<'a, W>>,
    words: W,
    direct: u64,
    hw: &mut H,
) -> Result<Cell, RefusedBy<H>> {
    let booted = booted.into();
    let (base, bytes) = booted.told.task.ok_or(Refused::NoFile)?;
    let memory = Firmware::new(words, direct);
    let file = Carried::new(&memory, base, bytes).ok_or(Refused::File)?;
    let seed = core::mem::take(booted.seed);
    build(
        booted.kernel,
        hw,
        booted.root,
        booted.told,
        seed,
        &file,
        booted.core,
    )
}
