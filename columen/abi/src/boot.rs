//! The boot information: what the kernel tells the root task at its
//! first instruction (hardware layer design §5b, H3-7).
//!
//! It is words in sealed, read-only frames whose capabilities are in
//! the root task's CNode, mapped read-only at the address the root
//! task finds in a register. Nothing in it is a pointer: every place
//! is a count of words from the first.
//!
//! A header of [`HEADER_WORDS`] words (those not used yet are zero), a directory of two words for
//! each table, then the tables. Every table says what it is, how many
//! entries it has and how many words each takes, so a newer kernel can
//! add tables and add words to the end of an entry: a reader skips a
//! table it does not know and the words it does not know of an entry.
//! [`VERSION`] changes only when a word that exists changes its
//! meaning, and a reader refuses any version but its own.
//!
//! The kernel writes it with [`Contents::write`] and the root task
//! reads it with [`Info::read`], the same code on both sides. The
//! reader takes nothing on trust all the same: no count or place in
//! the words can make it read outside them.

/// The first word: `COLUMEN` and a zero byte, as bytes in memory.
pub const MAGIC: u64 = u64::from_le_bytes(*b"COLUMEN\0");
/// The version of the layout.
pub const VERSION: u32 = 1;
/// How many words the header has.
pub const HEADER_WORDS: u16 = 16;
/// The most tables a reader looks through.
pub const MOST_TABLES: u16 = 64;
/// The most words the boot information has: 2 MiB of them.
pub const MOST_WORDS: u64 = 1 << 18;
/// The most words of an entry this crate knows.
const ENTRY_MOST: usize = 3;

/// The words of the header after the magic number, by place.
mod at {
    pub const VERSION: usize = 1;
    pub const WORDS: usize = 2;
    pub const SLOTS: usize = 3;
    pub const ROOT: usize = 4;
    pub const TIME: usize = 5;
    pub const LOST: usize = 6;
}

numbered! {
    /// The tables.
    pub enum Table: u16 {
        /// The blocks of memory the system is made from ([`Memory`]).
        Memory = 1, "memory";
        /// The ranges of device memory ([`Device`]).
        Device = 2, "device memory";
        /// The ranges of PCI configuration space ([`Config`]).
        Config = 3, "configuration space";
        /// The processors ([`Processor`]).
        Processor = 4, "processors";
        /// What the kernel took for itself ([`Taken`]).
        Taken = 5, "taken";
        /// The capabilities the root task starts with ([`Object`]).
        Object = 6, "objects";
        /// Memory the firmware keeps, which exists and is not handed
        /// out ([`Firmware`]).
        Firmware = 7, "firmware";
        /// The PCI functions and their groups ([`Function`]).
        Function = 8, "functions";
        /// What the devices of each group send their interrupts by
        /// ([`Group`]).
        Group = 9, "groups";
    }
}

numbered! {
    /// Why the kernel took a range of memory.
    pub enum Why: u32 {
        /// The kernel's image, as the loader placed it.
        Image = 1, "image";
        /// The page tables of the kernel's half.
        Tables = 2, "tables";
        /// The kernel's stacks.
        Stacks = 3, "stacks";
        /// The processor's own tables: segments, task state,
        /// interrupts, and the first state of the extended registers.
        Processor = 4, "processor";
        /// The headers of the objects made at boot and the root
        /// CNode's slots.
        Objects = 5, "objects";
        /// What each core keeps: its records.
        Cores = 6, "cores";
        /// Pages of a test image.
        Test = 7, "test";
        /// The IOMMUs' tables, command buffers and answer words.
        Iommu = 8, "iommu";
    }
}

numbered! {
    /// What a capability the root task starts with is.
    pub enum What: u32 {
        /// The root task's own CNode.
        Root = 1, "root";
        /// Its thread.
        Thread = 2, "thread";
        /// Its address space.
        Space = 3, "space";
        /// Its scheduling context.
        Sched = 4, "sched";
        /// The SchedControl object.
        SchedControl = 5, "sched control";
        /// The ExecGrant object.
        ExecGrant = 6, "exec grant";
        /// The IommuControl object.
        IommuControl = 7, "iommu control";
        /// A page table of its address space; the value is the
        /// address it stands for and, in the low bits, its level.
        PageTable = 8, "page table";
        /// A frame of its image; the value is the address it is
        /// mapped at and, in the low bits, its [`crate::Access`].
        Image = 9, "image";
        /// A frame of its stack; the value is the address it is
        /// mapped at.
        Stack = 10, "stack";
        /// A frame of this boot information; the value is the
        /// address it is mapped at.
        Info = 11, "boot information";
        /// The frame of trap stubs; the value is the address it is
        /// mapped at.
        TrapPage = 12, "trap page";
        /// An exec ticket; the value is the slot of the frame it is
        /// for.
        Ticket = 13, "ticket";
        /// A frame with random words for the root task, mapped to be
        /// read and written, so that the root task can take the
        /// words, overwrite them and delete the capability; the
        /// value is the address it is mapped at. This is the only
        /// capability to it, and the words are nowhere else: they
        /// share no input with the kernel's own key.
        Seed = 14, "seed";
        /// The IrqControl object.
        IrqControl = 15, "irq control";
        /// The frame of the rate page ([`crate::rate`]), sealed and
        /// to be read; the value is the address it is mapped at.
        /// There is none where the kernel does not know how often
        /// the time counter counts.
        Rate = 16, "rate page";
        /// The capability to every I/O port ([`crate::ports`]). There
        /// is none on a machine without ports.
        IoPorts = 17, "I/O ports";
    }
}

/// One kind of entry of a table.
pub trait Entry: Sized + Copy {
    /// The table it is an entry of.
    const TABLE: Table;
    /// How many words it takes: 1 to 3.
    const WORDS: u16;
    /// Its words; those beyond [`Entry::WORDS`] are not written.
    fn put(&self) -> [u64; 3];
    /// The entry of these words, or nothing if they are none. Words
    /// the table did not have are zero.
    fn get(words: [u64; 3]) -> Option<Self>;
}

fn low8(word: u64, shift: u32) -> u8 {
    u8::try_from(word.checked_shr(shift).unwrap_or(0) & 0xff).unwrap_or(0)
}

fn low16(word: u64, shift: u32) -> u16 {
    u16::try_from(word.checked_shr(shift).unwrap_or(0) & 0xffff).unwrap_or(0)
}

fn low32(word: u64, shift: u32) -> u32 {
    u32::try_from(word.checked_shr(shift).unwrap_or(0) & 0xffff_ffff).unwrap_or(0)
}

/// A block of memory the system is made from: an untyped object.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Memory {
    /// Where it begins.
    pub base: u64,
    /// Its size as a power of two.
    pub bits: u8,
    /// The slot of its capability in the root task's CNode.
    pub slot: u32,
}

impl Entry for Memory {
    const TABLE: Table = Table::Memory;
    const WORDS: u16 = 2;
    fn put(&self) -> [u64; 3] {
        [
            self.base,
            u64::from(self.bits) | u64::from(self.slot) << 32,
            0,
        ]
    }
    fn get([base, w, _]: [u64; 3]) -> Option<Self> {
        Some(Memory {
            base,
            bits: low8(w, 0),
            slot: low32(w, 32),
        })
    }
}

/// What a range of device memory belongs to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Identity {
    /// A device the firmware's tables name and no bus does.
    Platform,
    /// A base address register of a PCI function.
    Pci {
        /// The segment group.
        segment: u16,
        /// The bus.
        bus: u8,
        /// The device on it: 0 to 31.
        device: u8,
        /// The function of it: 0 to 7.
        function: u8,
        /// Which base address register: 0 to 5.
        bar: u8,
    },
}

/// The bit of an identity word that says "PCI".
const IS_PCI: u64 = 1 << 63;

/// A range of device memory: an untyped object only frames are made
/// from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Device {
    /// Where it begins.
    pub base: u64,
    /// Its size as a power of two.
    pub bits: u8,
    /// The slot of its capability in the root task's CNode.
    pub slot: u32,
    /// Whose it is.
    pub of: Identity,
}

impl Entry for Device {
    const TABLE: Table = Table::Device;
    const WORDS: u16 = 3;
    fn put(&self) -> [u64; 3] {
        [
            self.base,
            u64::from(self.bits) | u64::from(self.slot) << 32,
            match self.of {
                Identity::Platform => 0,
                Identity::Pci {
                    segment,
                    bus,
                    device,
                    function,
                    bar,
                } => {
                    IS_PCI
                        | u64::from(segment) << 32
                        | u64::from(bus) << 24
                        | u64::from(device) << 16
                        | u64::from(function) << 8
                        | u64::from(bar)
                }
            },
        ]
    }
    fn get([base, w, of]: [u64; 3]) -> Option<Self> {
        let of = match of {
            0 => Identity::Platform,
            of if of & IS_PCI != 0 && (of & !IS_PCI) >> 48 == 0 => {
                let pci = Identity::Pci {
                    segment: low16(of, 32),
                    bus: low8(of, 24),
                    device: low8(of, 16),
                    function: low8(of, 8),
                    bar: low8(of, 0),
                };
                let Identity::Pci {
                    device,
                    function,
                    bar,
                    ..
                } = pci
                else {
                    return None;
                };
                if device > 31 || function > 7 || bar > 5 {
                    return None;
                }
                pci
            }
            _ => return None,
        };
        Some(Device {
            base,
            bits: low8(w, 0),
            slot: low32(w, 32),
            of,
        })
    }
}

/// A piece of PCI configuration space: an untyped object only frames
/// are made from, like [`Device`]. A page of 4 KiB for each function,
/// in the order of their numbers; the pages of the functions the
/// kernel keeps to itself are in no piece, which is why a segment's
/// space comes in several.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Config {
    /// Where the piece begins.
    pub base: u64,
    /// Its size as a power of two, 12 at least.
    pub bits: u8,
    /// The slot of its capability in the root task's CNode.
    pub slot: u32,
    /// The segment group.
    pub segment: u16,
    /// The function its first page is of: bus, device and function in
    /// one number.
    pub first: u16,
}

impl Entry for Config {
    const TABLE: Table = Table::Config;
    const WORDS: u16 = 3;
    fn put(&self) -> [u64; 3] {
        [
            self.base,
            u64::from(self.bits) | u64::from(self.slot) << 32,
            u64::from(self.segment) | u64::from(self.first) << 16,
        ]
    }
    fn get([base, w, of]: [u64; 3]) -> Option<Self> {
        let c = Config {
            base,
            bits: low8(w, 0),
            slot: low32(w, 32),
            segment: low16(of, 0),
            first: low16(of, 16),
        };
        // The piece is pages, begins at a multiple of its size, and
        // ends within the segment's 65536 functions.
        let pages = 1u64.checked_shl(u32::from(c.bits).checked_sub(12)?)?;
        let fits = u64::from(c.first).checked_add(pages)? <= 1 << 16;
        (fits && base.trailing_zeros() >= u32::from(c.bits) && of >> 32 == 0).then_some(c)
    }
}

/// A PCI function the kernel found, and the group it is in: what
/// [`crate::Method::IommuControlIssueDevice`] is asked for by number.
/// The functions of a group cannot be told apart by the IOMMU, so a
/// domain is put before all of them or none.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Function {
    /// The segment group.
    pub segment: u16,
    /// Bus, device and function in one number.
    pub number: u16,
    /// Its group; `None` for a function the kernel keeps to itself
    /// (an IOMMU's own), which is in none and has no page in
    /// [`Config`].
    pub group: Option<u16>,
}

/// The bit of a function's word that says it has a group.
const HAS_GROUP: u64 = 1 << 48;

impl Entry for Function {
    const TABLE: Table = Table::Function;
    const WORDS: u16 = 1;
    fn put(&self) -> [u64; 3] {
        let group = self
            .group
            .map_or(0, |group| HAS_GROUP | u64::from(group) << 32);
        [
            u64::from(self.segment) | u64::from(self.number) << 16 | group,
            0,
            0,
        ]
    }
    fn get([w, ..]: [u64; 3]) -> Option<Self> {
        let grouped = w & HAS_GROUP != 0;
        if w >> 49 != 0 || (!grouped && low16(w, 32) != 0) {
            return None;
        }
        Some(Function {
            segment: low16(w, 0),
            number: low16(w, 16),
            group: grouped.then_some(low16(w, 32)),
        })
    }
}

/// How the devices of a group send their interrupts. A group stands in
/// this table once or not at all; one that does not has no messages
/// and no lines.
///
/// For entry `n` of the group's interrupt table a device writes
/// `first + n` to `address`. [`Group::entries`] is a power of two or
/// nought and [`Group::first`] a multiple of it, so that a device
/// that puts the entry into the low bits of the number, as plain MSI
/// does, says the same. Whoever sets a device up looks whether both fit
/// it: MSI has 16 bits for the number, and some functions 32 for the
/// address.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Group {
    /// The group's number, as in [`Function::group`].
    pub number: u16,
    /// How many entries its interrupt table has: at most 64.
    pub entries: u8,
    /// How many lines it has, wires of its own to the interrupt
    /// controller: at most 32. The first is index 96 of
    /// [`crate::Method::IrqControlIssueHandler`].
    pub lines: u8,
    /// What is written for entry 0.
    pub first: u32,
    /// Where it is written.
    pub address: u64,
}

impl Group {
    /// The most entries a group has.
    pub const MOST_ENTRIES: u8 = 64;
    /// The most lines a group has.
    pub const MOST_LINES: u8 = 32;
}

impl Entry for Group {
    const TABLE: Table = Table::Group;
    const WORDS: u16 = 2;
    fn put(&self) -> [u64; 3] {
        [
            u64::from(self.number)
                | u64::from(self.entries) << 16
                | u64::from(self.lines) << 24
                | u64::from(self.first) << 32,
            self.address,
            0,
        ]
    }
    fn get([w, address, _]: [u64; 3]) -> Option<Self> {
        let [_, _, entries, lines, ..] = w.to_le_bytes();
        let first = u32::try_from(w >> 32).ok()?;
        let whole = match entries {
            0 => (first, address) == (0, 0),
            n => n.is_power_of_two() && first.checked_rem(u32::from(n)) == Some(0),
        };
        if !whole || entries > Self::MOST_ENTRIES || lines > Self::MOST_LINES {
            return None;
        }
        Some(Group {
            number: low16(w, 0),
            entries,
            lines,
            first,
            address,
        })
    }
}

/// A processor. Its place in the table is its number in the kernel.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Processor {
    /// The number its interrupt controller has.
    pub apic: u32,
    /// Whether it is the one the root task starts on.
    pub boot: bool,
    /// Zero if it runs. Otherwise why it does not, one of [`left`]:
    /// nothing can be run on it, and a number this reader does not
    /// know means the same.
    pub left: u8,
}

/// Why a processor the firmware lists does not run
/// ([`Processor::left`]).
pub mod left {
    /// It runs.
    pub const RUNS: u8 = 0;
    /// The kernel started no other processor, or not this one.
    pub const NOT_STARTED: u8 = 1;
    /// It was started and did not answer.
    pub const NO_ANSWER: u8 = 2;
    /// It lacks features the kernel needs.
    pub const FEATURES: u8 = 3;
    /// A control register did not take its value.
    pub const CONTROL: u8 = 4;
    /// It has more memory type ranges than are compared.
    pub const RANGES: u8 = 5;
    /// The firmware left a register otherwise than on the boot
    /// processor, or its time counter is out of step with that
    /// one's.
    pub const UNLIKE: u8 = 6;
    /// Its memory type ranges were written as the boot processor's
    /// and did not take.
    pub const NOT_GIVEN: u8 = 7;
    /// Its floating-point and vector registers could not be turned
    /// on, or are not the boot processor's.
    pub const EXTENDED: u8 = 8;
    /// The registers of the ways into the kernel did not take.
    pub const CALLS: u8 = 9;
    /// Its interrupt controller is not as set.
    pub const CONTROLLER: u8 = 10;
    /// It arrived and nothing could be made of it.
    pub const NO_PLACE: u8 = 11;
}

impl Entry for Processor {
    const TABLE: Table = Table::Processor;
    const WORDS: u16 = 1;
    fn put(&self) -> [u64; 3] {
        [
            u64::from(self.apic) | u64::from(self.boot) << 32 | u64::from(self.left) << 40,
            0,
            0,
        ]
    }
    fn get([w, ..]: [u64; 3]) -> Option<Self> {
        Some(Processor {
            apic: low32(w, 0),
            boot: w >> 32 & 1 == 1,
            left: u8::try_from(w >> 40 & 0xff).ok()?,
        })
    }
}

/// A range of memory the kernel took for itself.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Taken {
    /// Where it begins.
    pub base: u64,
    /// How many bytes.
    pub bytes: u64,
    /// Why, as a number: see [`Taken::why`].
    pub why: u32,
}

impl Taken {
    /// Why, if this crate knows the reason.
    #[must_use]
    pub const fn why(&self) -> Option<Why> {
        Why::from_raw(self.why)
    }
}

impl Entry for Taken {
    const TABLE: Table = Table::Taken;
    const WORDS: u16 = 3;
    fn put(&self) -> [u64; 3] {
        [self.base, self.bytes, u64::from(self.why)]
    }
    fn get([base, bytes, why]: [u64; 3]) -> Option<Self> {
        Some(Taken {
            base,
            bytes,
            why: low32(why, 0),
        })
    }
}

/// A capability the root task starts with.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Object {
    /// What it is, as a number: see [`Object::what`].
    pub what: u32,
    /// Its slot in the root task's CNode.
    pub slot: u32,
    /// What [`What`] says of it.
    pub value: u64,
}

impl Object {
    /// What it is, if this crate knows it.
    #[must_use]
    pub const fn what(&self) -> Option<What> {
        What::from_raw(self.what)
    }
}

impl Entry for Object {
    const TABLE: Table = Table::Object;
    const WORDS: u16 = 2;
    fn put(&self) -> [u64; 3] {
        [
            u64::from(self.what) | u64::from(self.slot) << 32,
            self.value,
            0,
        ]
    }
    fn get([w, value, _]: [u64; 3]) -> Option<Self> {
        Some(Object {
            what: low32(w, 0),
            slot: low32(w, 32),
            value,
        })
    }
}

/// A range of memory the firmware keeps. The root task is told that
/// it exists and gets no capability to it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Firmware {
    /// Where it begins.
    pub base: u64,
    /// How many bytes.
    pub bytes: u64,
    /// The type the firmware's memory map gives it.
    pub kind: u32,
}

impl Entry for Firmware {
    const TABLE: Table = Table::Firmware;
    const WORDS: u16 = 3;
    fn put(&self) -> [u64; 3] {
        [self.base, self.bytes, u64::from(self.kind)]
    }
    fn get([base, bytes, kind]: [u64; 3]) -> Option<Self> {
        Some(Firmware {
            base,
            bytes,
            kind: low32(kind, 0),
        })
    }
}

/// What the header says.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Header {
    /// How many slots the root task's CNode has, as a power of two.
    pub root_slot_bits: u8,
    /// The number of the processor the root task starts on.
    pub boot_core: u32,
    /// The first slot of the CNode with nothing in it.
    pub free_first: u32,
    /// The slot after the last one with nothing in it: every slot
    /// from the first to here is empty.
    pub free_end: u32,
    /// How often the processor's time counter counts in a second:
    /// what the processor says, else what the kernel measured against
    /// the power management timer (two measurements within a part in
    /// a thousand), else 0. Never a guess.
    pub time_hz: u64,
    /// Bytes of free memory that fit in no block and went to nobody.
    pub lost: u64,
}

/// Everything the kernel says.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Contents<'a> {
    /// The header.
    pub header: Header,
    /// The blocks of memory.
    pub memory: &'a [Memory],
    /// The ranges of device memory.
    pub devices: &'a [Device],
    /// The ranges of configuration space.
    pub config: &'a [Config],
    /// The processors, in the kernel's numbering.
    pub processors: &'a [Processor],
    /// What the kernel took.
    pub taken: &'a [Taken],
    /// The capabilities the root task starts with.
    pub objects: &'a [Object],
    /// What the firmware keeps.
    pub firmware: &'a [Firmware],
    /// The PCI functions.
    pub functions: &'a [Function],
    /// How each group's devices send their interrupts.
    pub groups: &'a [Group],
}

/// How many tables [`Contents`] writes.
const TABLES: u16 = 9;

fn table_words<E: Entry>(entries: &[E]) -> Option<u64> {
    u64::try_from(entries.len())
        .ok()?
        .checked_mul(u64::from(E::WORDS))
}

impl Contents<'_> {
    /// How many words it takes, or nothing if that is more than
    /// [`MOST_WORDS`].
    #[must_use]
    pub fn words(&self) -> Option<u64> {
        let fixed = u64::from(HEADER_WORDS).checked_add(u64::from(TABLES).checked_mul(2)?)?;
        let total = [
            table_words(self.memory),
            table_words(self.devices),
            table_words(self.config),
            table_words(self.processors),
            table_words(self.taken),
            table_words(self.objects),
            table_words(self.firmware),
            table_words(self.functions),
            table_words(self.groups),
        ]
        .into_iter()
        .try_fold(fixed, |sum, n| sum.checked_add(n?))?;
        (total <= MOST_WORDS).then_some(total)
    }

    /// Write every word through `put`, which takes the word's place
    /// (counted from the first) and the word. Each place is written
    /// once, in rising order.
    ///
    /// Returns how many words were written: [`Contents::words`].
    /// Nothing if that is too many, a table has more than 2^32
    /// entries, or `put` refused.
    pub fn write(&self, mut put: impl FnMut(u64, u64) -> Option<()>) -> Option<u64> {
        let total = self.words()?;
        let h = self.header;
        let mut header = [0u64; 16];
        const _: () = assert!(HEADER_WORDS == 16);
        *header.get_mut(0)? = MAGIC;
        *header.get_mut(at::VERSION)? =
            u64::from(VERSION) | u64::from(HEADER_WORDS) << 32 | u64::from(TABLES) << 48;
        *header.get_mut(at::WORDS)? = total;
        *header.get_mut(at::SLOTS)? = u64::from(h.free_first) | u64::from(h.free_end) << 32;
        *header.get_mut(at::ROOT)? = u64::from(h.root_slot_bits) | u64::from(h.boot_core) << 32;
        *header.get_mut(at::TIME)? = h.time_hz;
        *header.get_mut(at::LOST)? = h.lost;
        for (i, word) in (0u64..).zip(header) {
            put(i, word)?;
        }
        // The directory, then the tables in the same order.
        let first = u64::from(HEADER_WORDS).checked_add(u64::from(TABLES).checked_mul(2)?)?;
        let lines = [
            line(self.memory)?,
            line(self.devices)?,
            line(self.config)?,
            line(self.processors)?,
            line(self.taken)?,
            line(self.objects)?,
            line(self.firmware)?,
            line(self.functions)?,
            line(self.groups)?,
        ];
        let mut next = first;
        let mut entry = u64::from(HEADER_WORDS);
        for (word, words) in lines {
            put(entry, word)?;
            put(entry.checked_add(1)?, next)?;
            entry = entry.checked_add(2)?;
            next = next.checked_add(words)?;
        }
        let mut next = first;
        next = entries(self.memory, next, &mut put)?;
        next = entries(self.devices, next, &mut put)?;
        next = entries(self.config, next, &mut put)?;
        next = entries(self.processors, next, &mut put)?;
        next = entries(self.taken, next, &mut put)?;
        next = entries(self.objects, next, &mut put)?;
        next = entries(self.firmware, next, &mut put)?;
        next = entries(self.functions, next, &mut put)?;
        next = entries(self.groups, next, &mut put)?;
        (next == total).then_some(total)
    }
}

/// The first word of a table's line in the directory, and how many
/// words the table takes.
fn line<E: Entry>(entries: &[E]) -> Option<(u64, u64)> {
    let count = u32::try_from(entries.len()).ok()?;
    Some((
        u64::from(E::TABLE.raw()) | u64::from(E::WORDS) << 16 | u64::from(count) << 32,
        table_words(entries)?,
    ))
}

fn entries<E: Entry>(
    entries: &[E],
    mut next: u64,
    put: &mut impl FnMut(u64, u64) -> Option<()>,
) -> Option<u64> {
    for e in entries {
        for word in e.put().into_iter().take(usize::from(E::WORDS)) {
            put(next, word)?;
            next = next.checked_add(1)?;
        }
    }
    Some(next)
}

/// Why words are not boot information this crate reads.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// Fewer words than a header, or than the header says there are.
    Short,
    /// The first word is not [`MAGIC`].
    Magic,
    /// Another version: this one.
    Version(u32),
    /// The header's own numbers cannot be: its size, the number of
    /// tables, the number of words.
    Header,
    /// The table at this place of the directory lies outside the
    /// words, or over the header or the directory, or has entries of
    /// no words.
    Table(u16),
}

/// Boot information, read.
#[derive(Clone, Copy, Debug)]
pub struct Info<'a> {
    /// Exactly the words the header counts.
    words: &'a [u64],
    /// How many words the header has.
    header: usize,
    /// How many tables the directory has.
    tables: u16,
}

/// A table as its line in the directory describes it.
#[derive(Clone, Copy)]
struct Line {
    table: u16,
    entry_words: usize,
    count: usize,
    at: usize,
}

impl<'a> Info<'a> {
    /// How many words the boot information has, from its first
    /// [`HEADER_WORDS`] words: what a program asks before it reads
    /// the rest. `None` if those are not the beginning of one.
    #[must_use]
    pub fn length(header: &[u64]) -> Option<usize> {
        if header.len() < usize::from(HEADER_WORDS) || header.first() != Some(&MAGIC) {
            return None;
        }
        let total = header.get(at::WORDS).copied()?;
        if total < u64::from(HEADER_WORDS) || total > MOST_WORDS {
            return None;
        }
        usize::try_from(total).ok()
    }

    /// Read `words`, which may be more than the boot information
    /// takes (the rest of its last frame).
    ///
    /// # Errors
    /// [`Error`]. Every table of the directory is checked here, the
    /// ones this crate does not know as well.
    pub fn read(words: &'a [u64]) -> Result<Info<'a>, Error> {
        let word = |i: usize| words.get(i).copied().ok_or(Error::Short);
        if words.len() < usize::from(HEADER_WORDS) {
            return Err(Error::Short);
        }
        if word(0)? != MAGIC {
            return Err(Error::Magic);
        }
        let v = word(at::VERSION)?;
        let version = low32(v, 0);
        if version != VERSION {
            return Err(Error::Version(version));
        }
        let (header, tables) = (low16(v, 32), low16(v, 48));
        if header < HEADER_WORDS || tables > MOST_TABLES {
            return Err(Error::Header);
        }
        let total = word(at::WORDS)?;
        if total > MOST_WORDS {
            return Err(Error::Header);
        }
        let total = usize::try_from(total).map_err(|_| Error::Header)?;
        let header = usize::from(header);
        let first = usize::from(tables)
            .checked_mul(2)
            .and_then(|d| d.checked_add(header))
            .filter(|first| *first <= total)
            .ok_or(Error::Header)?;
        let words = words.get(..total).ok_or(Error::Short)?;
        let info = Info {
            words,
            header,
            tables,
        };
        for i in 0..tables {
            let l = info.line(i).ok_or(Error::Table(i))?;
            let end = l
                .count
                .checked_mul(l.entry_words)
                .and_then(|n| n.checked_add(l.at));
            let inside = l.at >= first && end.is_some_and(|end| end <= total);
            if !inside || (l.count != 0 && l.entry_words == 0) {
                return Err(Error::Table(i));
            }
        }
        Ok(info)
    }

    fn line(&self, i: u16) -> Option<Line> {
        let place = usize::from(i).checked_mul(2)?.checked_add(self.header)?;
        let word = *self.words.get(place)?;
        let at = *self.words.get(place.checked_add(1)?)?;
        Some(Line {
            table: low16(word, 0),
            entry_words: usize::from(low16(word, 16)),
            count: usize::try_from(low32(word, 32)).ok()?,
            at: usize::try_from(at).ok()?,
        })
    }

    /// How many words the boot information takes.
    #[must_use]
    pub fn words(&self) -> usize {
        self.words.len()
    }

    /// What the header says.
    #[must_use]
    pub fn header(&self) -> Header {
        let word = |i: usize| self.words.get(i).copied().unwrap_or(0);
        let (slots, root) = (word(at::SLOTS), word(at::ROOT));
        Header {
            root_slot_bits: low8(root, 0),
            boot_core: low32(root, 32),
            free_first: low32(slots, 0),
            free_end: low32(slots, 32),
            time_hz: word(at::TIME),
            lost: word(at::LOST),
        }
    }

    /// The entries of the first table of `E`'s kind whose entries are
    /// at least as long as this crate knows them; none if there is no
    /// such table. An entry whose words are none of `E` is left out.
    pub fn entries<E: Entry>(&self) -> impl Iterator<Item = E> + 'a {
        let line = self.table::<E>();
        let words = self.words;
        let (count, each, at) = line.map_or((0, 1, 0), |l| (l.count, l.entry_words, l.at));
        (0..count).filter_map(move |n| {
            let start = n.checked_mul(each)?.checked_add(at)?;
            let mut entry = [0u64; ENTRY_MOST];
            for (i, place) in entry.iter_mut().enumerate().take(usize::from(E::WORDS)) {
                *place = *words.get(start.checked_add(i)?)?;
            }
            E::get(entry)
        })
    }

    /// How many entries the table of `E`'s kind has, counting those
    /// [`Info::entries`] leaves out.
    #[must_use]
    pub fn count<E: Entry>(&self) -> usize {
        self.table::<E>().map_or(0, |l| l.count)
    }

    /// The first table of `E`'s kind whose entries are at least as
    /// long as this crate knows them.
    fn table<E: Entry>(&self) -> Option<Line> {
        (0..self.tables)
            .filter_map(|i| self.line(i))
            .find(|l| l.table == E::TABLE.raw() && l.entry_words >= usize::from(E::WORDS))
    }
}
