//! The end of every boot, the same on every architecture: the kernel
//! proper's memory, the root task's, the key, and the first objects.
//!
//! An architecture's half of the boot comes first
//! ([`crate::x86_64::boot`]). It turns the processor on, checks the
//! tables it runs on, reads what the firmware says of the machine,
//! takes what it needs of the free memory and silences the devices.
//! What it found it hands over in one [`Found`], and nothing here asks
//! what machine it is.

use crate::{handed, Platform};
use columen_abi::boot::{self as told, left, Memory, Processor, Taken, Why};
use columen_core::Architecture;
use columen_core::{
    Boot, CoreMemory, DeviceMemory, Fault, Groups, Header, Kernel, Keys, MoreMemory, Owned, Phys,
    BOOT_UNTYPED_INDEX, HEADER_BYTES, MAX_UNTYPED_BITS, RECORD_FULL, SLOT_BYTES,
};
use columen_hal::acpi;
use columen_hal::memory::{Block, Free, PAGE};
use columen_hal::ram::{Ram, Words};
use core::fmt::Write;

/// How many slots the root task's first CNode has, as a power of two.
pub const ROOT_SLOT_BITS: u8 = 9;
// The blocks of memory take slots upwards from the first, the ranges
// of device memory downwards from the SchedControl's: with the most
// of each there are, and the few fixed slots, they do not meet.
const _: () = assert!(1usize << ROOT_SLOT_BITS >= MOST_BLOCKS + handed::MOST_RANGES + 16);
/// The most blocks of memory handed to the root task. Each has a slot
/// in its CNode.
pub const MOST_BLOCKS: usize = 64;
/// How much of the free memory may be in no block, as one part in
/// this many, before the kernel refuses to boot (review of C-H1-1).
pub const MOST_LOST: u64 = 100;
/// How often each of the processor's two sources is asked for one
/// random number before the kernel gives up.
pub const RANDOM_TRIES: u32 = 64;

/// Where the headers of the objects made at boot are, 0 for none.
#[cfg(feature = "checking")]
pub type SweepsFrom = [u64; 256];

/// The most ranges of memory the kernel says it took.
pub const MOST_TAKEN: usize = 20;

/// What the boot information will say, kept from the boot to where
/// the first cell is built.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Told {
    /// The blocks of memory, in the order of their slots: block `n`
    /// is at slot [`BOOT_UNTYPED_INDEX`] `+ n` of the root CNode.
    pub memory: [Memory; MOST_BLOCKS],
    /// How many of them there are.
    pub memory_count: usize,
    /// What the kernel took of the free memory.
    pub taken: [Taken; MOST_TAKEN],
    /// How many of them there are.
    pub taken_count: usize,
    /// The processors, in the kernel's numbering; the boot is on the
    /// first.
    pub processors: [Processor; acpi::MAX_PROCESSORS],
    /// How many of them there are.
    pub processor_count: usize,
    /// How often the time counter counts in a second, or 0.
    pub time_hz: u64,
    /// Bytes of free memory in no block.
    pub lost: u64,
    /// Where the root task's file is and how many bytes it has.
    pub task: Option<(u64, u64)>,
    /// The first slot of the root CNode with nothing in it, and the
    /// slot after the last such.
    pub free_slots: (u32, u32),
    /// The slots of the SchedControl, the IommuControl, the
    /// ExecGrant and the IrqControl.
    pub controls: [u32; 4],
    /// The slot of the rate page's capability, where there is one.
    pub rate: Option<u32>,
    /// The slot of the capability to the I/O ports, on a machine that
    /// has them.
    pub io_ports: Option<u32>,
    /// The ranges of registers of devices, each with the slot of its
    /// untyped object.
    pub devices: [told::Device; handed::MOST_RANGES],
    /// How many of them there are.
    pub device_count: usize,
    /// The pieces of configuration space, likewise.
    pub config: [told::Config; handed::MOST_RANGES],
    /// How many of them there are.
    pub config_count: usize,
    /// The PCI functions and their groups.
    pub functions: [told::Function; handed::MOST_LISTED],
    /// How many of them there are.
    pub function_count: usize,
    /// How the devices send their interrupts.
    pub sends: handed::Sends,
}

/// One number of `tries` from a source of the processor's that is
/// not nothing, not all zeros or all ones (what a broken generator
/// gives with its flag set), and none of `not`.
fn drawn(mut source: impl FnMut() -> Option<u64>, not: &[u64]) -> Option<u64> {
    (0..RANDOM_TRIES)
        .filter_map(|_| source())
        .find(|r| *r != 0 && *r != u64::MAX && !not.contains(r))
}

/// Spread the bits of a number that has few (the finishing step of
/// SplitMix64). Not a hash to rely on: the key's strength is the
/// random numbers', and this only keeps a count of time from
/// cancelling against them.
const fn stir(x: u64) -> u64 {
    let x = (x ^ x >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let x = (x ^ x >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ x >> 31
}

fn bytes_of(bits: u8) -> u64 {
    1u64.checked_shl(u32::from(bits)).unwrap_or(0)
}

/// The most of one run past a budget that comes off the thread's
/// next budgets, in microseconds (kernel spec §8.2, point 3a). It is
/// to be no less than the longest the kernel keeps a core from
/// ending a budget: a thread that makes its longest calls as its
/// budgets end would have the difference for nothing. A machine on
/// which that takes longer has a bound of [`MOST_OWED_STEPS`].
pub const MOST_OWED_MICROS: u64 = 150;

/// The same bound in steps of zeroing (kernel spec §3.4a), as long as
/// this machine takes for one. The larger of the two holds. The
/// longest work one entry does is a receive that sends away as many
/// callers as it has steps, which reads and writes an eighth as many
/// words, though not in a row (review finding C-B-15).
pub const MOST_OWED_STEPS: u64 = 16;

/// The least time ahead for which a core's timer is set, in
/// microseconds, on a machine that is no slower than processors are:
/// more than the way from that write to a program's first
/// instruction and some instructions of the program.
pub const LEAST_AHEAD_MICROS: u64 = 5;

/// The same in times as long as the machine takes to read the time
/// and write the timer, which is most of what that way is on a
/// machine where it is slow. The larger of the two holds.
pub const LEAST_AHEAD_WRITES: u64 = 8;

/// The least time ahead for which a core's timer is set, in counts of
/// the time counter, which counts `hz` times a second: from the middle
/// one of a few writes that leave the timer off, since a hypervisor may
/// take the processor in one, and the first is met cold. `once` makes
/// one such write and answers how many counts it took. Never nought,
/// which [`Found::check`] refuses.
pub fn least_ahead(hz: u64, mut once: impl FnMut() -> u64) -> u64 {
    let mut took = [0u64; 5];
    for one in &mut took {
        *one = once();
    }
    took.sort_unstable();
    let [_, _, middle, ..] = took;
    (LEAST_AHEAD_MICROS.saturating_mul(hz) / 1_000_000)
        .max(LEAST_AHEAD_WRITES.saturating_mul(middle))
        .max(1)
}

/// The counts one step of zeroing takes at `base`, which nobody uses
/// yet: the least of a few, since a hypervisor may give the memory at
/// its first use, or take the processor meanwhile.
fn step_takes<P: Platform>(
    p: &P,
    mem: &mut impl columen_core::Mem,
    base: Phys,
) -> Result<u64, Fault> {
    let mut least = u64::MAX;
    for _ in 0..4 {
        let from = p.time();
        mem.zero(base, columen_abi::ZERO_STEP / 8)?;
        least = least.min(p.time().wrapping_sub(from));
    }
    Ok(least)
}

/// What was taken of the free memory, written down for the root task
/// with the reason.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Notes {
    taken: [Taken; MOST_TAKEN],
    count: usize,
}

impl Notes {
    /// What was written down.
    fn ranges(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.taken
            .iter()
            .take(self.count)
            .map(|t| (t.base, t.bytes))
    }

    /// Nothing taken.
    #[must_use]
    pub const fn none() -> Notes {
        Notes {
            taken: [Taken {
                base: 0,
                bytes: 0,
                why: 0,
            }; MOST_TAKEN],
            count: 0,
        }
    }

    /// `pages` pages at `base` were taken. One more than there is
    /// room for is counted, and stops the boot at its end.
    pub fn note(&mut self, base: u64, pages: u64, why: Why) {
        if let Some(place) = self.taken.get_mut(self.count) {
            *place = Taken {
                base,
                bytes: pages.saturating_mul(PAGE),
                why: why.raw(),
            };
        }
        self.count = self.count.saturating_add(1);
    }
}

/// The random bytes the firmware gave. The kernel's and the root
/// task's share nothing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Seeds {
    /// For the kernel's key.
    pub kernel: [u64; 4],
    /// For the root task.
    pub task: [u64; 4],
    /// Whether it gave any.
    pub given: bool,
    /// Whether they are enough on a processor with no random numbers
    /// of its own. Where this is `false`, as on x86-64, such a
    /// processor stops the boot, and so it does where the firmware
    /// gave none.
    pub enough: bool,
}

/// What an architecture's half of the boot found of the machine, all
/// of it checked there.
#[derive(Debug)]
pub struct Found<'a, W: Words> {
    /// Physical memory.
    pub words: W,
    /// The free memory, without what was taken so far and what
    /// belongs to nobody.
    pub free: Free,
    /// How many bytes of it there were before anything was taken.
    pub free_bytes: u64,
    /// What was taken.
    pub notes: Notes,
    /// Every processor by the number its interrupt controller knows
    /// it by, in the kernel's numbering: at least one.
    pub processors: &'a [u32],
    /// Which of them this is.
    pub boot_core: u8,
    /// How often the time counter counts in a second, if that is
    /// known.
    pub time_hz: Option<u64>,
    /// The least time ahead for which a core's timer is set.
    pub least: u64,
    /// How many vectors a core has for devices' interrupts: 0 where
    /// none can be delivered safely.
    pub vectors: u8,
    /// How many groups of devices there are behind the IOMMUs that
    /// were started: 0 where no device is given out.
    pub groups: u16,
    /// Whether the machine has I/O ports.
    pub ports: bool,
    /// The ranges of device memory for the root task.
    pub handed: &'a handed::Handed,
    /// The registers no object may ever lie over.
    pub fenced: &'a [Owned],
    /// Where the root task's file is and how many bytes it has.
    pub task: Option<(u64, u64)>,
    /// The firmware's random bytes.
    pub seeds: Seeds,
    /// The processor's entropy source ([`Platform::seed`]) by its
    /// name, if it has one.
    pub source: Option<&'static str>,
    /// Its generator ([`Platform::random`]), likewise.
    pub generator: Option<&'static str>,
    /// When the kernel was entered and when its tables were checked.
    pub times: [u64; 2],
}

/// Whether two ranges, each a base and a size in bytes, have a byte in
/// common. One that ends beyond the last address meets everything.
fn meet((a, a_bytes): (u64, u64), (b, b_bytes): (u64, u64)) -> bool {
    match (a.checked_add(a_bytes), b.checked_add(b_bytes)) {
        (Some(a_end), Some(b_end)) => a < b_end && b < a_end,
        _ => true,
    }
}

impl<W: Words> Found<'_, W> {
    /// What an architecture's half may have got wrong and nothing
    /// later would notice (review finding C-SD-2). Looked at before
    /// anything is made of it.
    ///
    /// # Errors
    /// What is wrong.
    pub fn check(&self) -> Result<(), &'static str> {
        // The processors: each once, and this is one of them.
        if usize::from(self.boot_core) >= self.processors.len() {
            return Err("the core that boots is not among the processors");
        }
        let twice = |(n, id): (usize, &u32)| self.processors.iter().take(n).any(|o| o == id);
        if self.processors.iter().enumerate().any(twice) {
            return Err("two processors have one number");
        }
        // A timer set for no time ahead lets a thread come back
        // without an instruction made (review finding C-B-16).
        let micros = |n: u64| n.saturating_mul(self.time_hz.unwrap_or(0)) / 1_000_000;
        // On a machine whose rate nobody knows too.
        if self.least < micros(LEAST_AHEAD_MICROS).max(1) {
            return Err("a timer's least lead is shorter than any machine's");
        }
        // The free memory is nobody's, all of it.
        let meets_free = |range| {
            self.free
                .ranges()
                .any(|(a, end)| meet(range, (a, end.saturating_sub(a))))
        };
        if self
            .fenced
            .iter()
            .any(|o| meets_free((o.base.raw(), o.bytes)))
        {
            return Err("registers of the kernel's lie in free memory");
        }
        let device = |r: &handed::Range| (r.base, bytes_of(r.bits));
        if self.handed.ranges().iter().map(device).any(meets_free) {
            return Err("a device's registers lie in free memory");
        }
        let fenced = |range| {
            self.fenced
                .iter()
                .any(|o| meet(range, (o.base.raw(), o.bytes)))
        };
        if self.handed.ranges().iter().map(device).any(fenced) {
            return Err("a device's registers are the kernel's");
        }
        if self
            .task
            .is_some_and(|(base, bytes)| bytes == 0 || meets_free((base, bytes)))
        {
            return Err("the first program's file is empty or lies in free memory");
        }
        if self.notes.ranges().any(meets_free) {
            return Err("what was taken is still free");
        }
        let noted = self
            .notes
            .ranges()
            .fold(0u64, |all, (_, bytes)| all.saturating_add(bytes));
        if self.free.bytes().checked_add(noted) != Some(self.free_bytes) {
            return Err("what was taken and what is free are not what there was");
        }
        Ok(())
    }

    /// Whether the firmware's bytes are all the random numbers there
    /// are.
    const fn alone(&self) -> bool {
        self.source.is_none() && self.generator.is_none() && self.seeds.enough && self.seeds.given
    }
}

impl Seeds {
    /// Whether no word says by itself that it is not random: none is
    /// nought or all ones, and no two are one, the kernel's and the
    /// root task's among them. A firmware that gives the same bytes
    /// at every start is not found by this, nor by anything else here
    /// (review finding C-SD-1).
    fn plausible(&self) -> bool {
        let mut all = self.kernel.iter().chain(&self.task);
        let mut whole = true;
        while let Some(word) = all.next() {
            whole &= *word != 0 && *word != u64::MAX && !all.clone().any(|o| o == word);
        }
        whole
    }
}

/// Why the boot stopped here, after a line that says so.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refused {
    /// An architecture's half found what cannot be ([`Found::check`]).
    Found(&'static str),
    /// Not enough free memory for the kernel's own objects.
    NoMemory,
    /// Too much free memory would be handed to nobody: this many
    /// bytes.
    Lost(u64),
    /// No random numbers.
    NoRandom,
    /// The page tables could not be reached or are not as they were
    /// made.
    Tables,
    /// The kernel proper refused its boot.
    Kernel(Fault),
}

/// What [`rest`] made.
#[derive(Debug)]
pub struct Made<W: Words> {
    /// The kernel.
    pub kernel: Kernel<Ram<W>>,
    /// The root task's CNode.
    pub root: Header,
    /// Random words for the root task. They share no input with the
    /// kernel's key.
    pub seed: [u64; 4],
    /// What the root task will be told.
    pub told: Told,
    /// Bytes the kernel took for its own objects.
    pub taken: u64,
    /// Blocks of memory handed to the root task.
    pub blocks: usize,
    /// Bytes in them.
    pub handed: u64,
    /// Bytes of free memory in no block.
    pub lost: u64,
    /// Whether all of the processor's numbers came from its entropy
    /// source and not its generator.
    pub from_seed: bool,
    /// Where a sweep of the kernel's state begins.
    #[cfg(feature = "checking")]
    pub sweeps_from: SweepsFrom,
}

/// A record that says nothing yet: a constant, so that it is written
/// where it is wanted and nowhere before.
const NOTHING_TOLD: Told = Told {
    memory: [Memory {
        base: 0,
        bits: 0,
        slot: 0,
    }; MOST_BLOCKS],
    memory_count: 0,
    taken: Notes::none().taken,
    taken_count: 0,
    processors: [Processor {
        apic: 0,
        boot: false,
        left: left::NOT_STARTED,
    }; acpi::MAX_PROCESSORS],
    processor_count: 0,
    time_hz: 0,
    lost: 0,
    task: None,
    free_slots: (0, 0),
    rate: None,
    io_ports: None,
    controls: [0; 4],
    devices: [told::Device {
        base: 0,
        bits: 0,
        slot: 0,
        of: told::Identity::Platform,
    }; handed::MOST_RANGES],
    device_count: 0,
    config: [told::Config {
        base: 0,
        bits: 12,
        slot: 0,
        segment: 0,
        first: 0,
    }; handed::MOST_RANGES],
    config_count: 0,
    functions: [told::Function {
        segment: 0,
        number: 0,
        group: None,
    }; handed::MOST_LISTED],
    function_count: 0,
    sends: handed::Sends::Nothing,
};

/// What the root task is told of what the kernel is about to be made
/// with, but for what was taken. A function of its own, with nothing of
/// the kernel's on its stack.
#[inline(never)]
fn tell(
    told: &mut Told,
    (processors, boot_core): (&[u32], u8),
    handed: &handed::Handed,
    (time_hz, task): (Option<u64>, Option<(u64, u64)>),
    boot: &Boot<'_>,
    blocks: &[Block],
    lost: u64,
) -> Result<(), Refused> {
    told.memory_count = blocks.len();
    told.processor_count = processors.len();
    told.time_hz = time_hz.unwrap_or(0);
    told.lost = lost;
    told.task = task;
    // The ranges of device memory after the first take the slots
    // downwards from the one before the SchedControl's, and the
    // IrqControl the one below them, then the published page and
    // the I/O ports, whose slot stays empty where there are none.
    told.free_slots = (
        boot.memory_index_of(u32::try_from(boot.more.len()).map_err(|_| Refused::NoMemory)?),
        boot.io_ports_index(),
    );
    told.rate = boot.published.map(|_| boot.published_index());
    told.io_ports = boot.io_ports.map(|_| boot.io_ports_index());
    told.controls = [
        boot.sched_control_index(),
        boot.iommu_control_index(),
        boot.exec_grant_index(),
        boot.irq_control_index(),
    ];
    told.function_count = handed.functions().len();
    for (to, from) in told.functions.iter_mut().zip(handed.functions()) {
        *to = *from;
    }
    told.sends = handed.sends;
    for (n, range) in (0u32..).zip(handed.ranges()) {
        let slot = boot.device_index_of(n);
        match range.of {
            handed::Of::Registers {
                segment,
                number,
                bar,
            } => {
                let [bus, low] = number.to_be_bytes();
                if let Some(place) = told.devices.get_mut(told.device_count) {
                    *place = told::Device {
                        base: range.base,
                        bits: range.bits,
                        slot,
                        of: told::Identity::Pci {
                            segment,
                            bus,
                            device: low >> 3,
                            function: low & 7,
                            bar,
                        },
                    };
                    told.device_count = told.device_count.saturating_add(1);
                }
            }
            handed::Of::Config { segment, first } => {
                if let Some(place) = told.config.get_mut(told.config_count) {
                    *place = told::Config {
                        base: range.base,
                        bits: range.bits,
                        slot,
                        segment,
                        first,
                    };
                    told.config_count = told.config_count.saturating_add(1);
                }
            }
        }
    }
    for (slot, (to, from)) in (BOOT_UNTYPED_INDEX..).zip(told.memory.iter_mut().zip(blocks)) {
        *to = Memory {
            base: from.base,
            bits: from.bits,
            slot,
        };
    }
    for (n, (to, from)) in told.processors.iter_mut().zip(processors).enumerate() {
        *to = Processor {
            apic: *from,
            boot: n == usize::from(boot_core),
            // The image starts the others, and says here how that
            // went before the first cell is told.
            left: if n == usize::from(boot_core) {
                left::RUNS
            } else {
                left::NOT_STARTED
            },
        };
    }
    Ok(())
}

/// Make the kernel proper on the machine that was `found`, with its
/// first objects, and start the core that boots.
///
/// `half` writes the kernel's half of every address space into a page
/// of the kernel proper's memory, and checks it there. Asked only on
/// an architecture whose address spaces have one
/// ([`Architecture::KERNEL_HALF`]).
///
/// # Errors
/// [`Refused`], after a line that says why.
pub fn rest<P: Platform, L: Write>(
    p: &mut P,
    log: &mut L,
    found: Found<'_, P::Words>,
    half: impl FnOnce(&mut Ram<P::Words>, Phys, &mut L) -> Result<(), Refused>,
) -> Result<Made<P::Words>, Refused> {
    macro_rules! say {
        ($($arg:tt)*) => { let _ = writeln!(log, $($arg)*); };
    }
    let cores = u8::try_from(found.processors.len()).map_err(|_| Refused::NoMemory)?;
    let halved = <<P::Words as Words>::Arch as Architecture>::KERNEL_HALF;
    if let Err(why) = found.check() {
        say!("columen: STOP what was found of the machine: {why}");
        return Err(Refused::Found(why));
    }
    let alone = found.alone();
    if alone && !found.seeds.plausible() {
        say!("columen: STOP the firmware's random bytes are not random, and there are no others");
        return Err(Refused::NoRandom);
    }

    // The kernel proper's memory, taken once. What was free is what it
    // reaches from then on; what is left of it is counted in the same
    // record, so that there are two on the stack and no third.
    let mut notes = found.notes;
    let mut free = found.free.clone();
    let mut take = |bytes: u64| -> Result<Phys, Refused> {
        free.take(bytes, PAGE)
            .and_then(Phys::new)
            .ok_or(Refused::NoMemory)
    };
    let core_memory = |base| CoreMemory {
        base,
        cores,
        record_full: RECORD_FULL,
        vectors: found.vectors,
    };
    let root_bytes = bytes_of(ROOT_SLOT_BITS).saturating_mul(SLOT_BYTES);
    let header_room = u64::try_from(MOST_BLOCKS)
        .unwrap_or(u64::MAX)
        .saturating_add(8)
        .saturating_add(u64::try_from(handed::MOST_RANGES).unwrap_or(u64::MAX))
        .saturating_mul(HEADER_BYTES);
    // What programs turn the time counter's count into nanoseconds
    // with (kernel design §8.1): nothing where nobody says how often
    // the counter counts.
    let rate = columen_abi::rate::Rate::of(found.time_hz.unwrap_or(0));
    let core_bytes = core_memory(Phys::new(0).ok_or(Refused::NoMemory)?)
        .words()
        .saturating_mul(8);
    // A place for each group of devices: its Device object's header
    // and what the kernel keeps of the group beside it.
    let places = found.groups;
    let group_bytes = u64::from(places).saturating_mul(2 * HEADER_BYTES);
    let taken = (|| {
        Ok((
            if halved { Some(take(PAGE)?) } else { None },
            take(root_bytes)?,
            take(header_room)?,
            take(core_bytes)?,
            if places == 0 {
                None
            } else {
                Some(take(group_bytes)?)
            },
            // The rate page, where the rate is known.
            match rate {
                None => None,
                Some(_) => Some(take(PAGE)?),
            },
        ))
    })();
    let (template, root_body, headers, core_base, group_base, rate_page) =
        taken.inspect_err(|_: &Refused| {
            say!("columen: STOP not enough free memory for the kernel's objects");
        })?;
    let taken_bytes = found.free_bytes.saturating_sub(free.bytes());
    let pages = |bytes: u64| bytes.div_ceil(PAGE);
    let mut note = |base, pages, why| notes.note(base, pages, why);
    if let Some(template) = template {
        note(template.raw(), 1, Why::Tables);
    }
    note(root_body.raw(), pages(root_bytes), Why::Objects);
    note(headers.raw(), pages(header_room), Why::Objects);
    note(core_base.raw(), pages(core_bytes), Why::Cores);
    if let Some(base) = group_base {
        note(base.raw(), pages(group_bytes), Why::Iommu);
    }
    if let Some(page) = rate_page {
        note(page.raw(), 1, Why::Objects);
    }
    if notes.count > MOST_TAKEN {
        say!("columen: STOP the kernel took more ranges than it has room to say");
        return Err(Refused::NoMemory);
    }

    // What is left, in blocks, for the root task.
    let mut blocks = [Block { base: 0, bits: 0 }; MOST_BLOCKS];
    let (count, lost) = free.largest_blocks(MAX_UNTYPED_BITS, &mut blocks);
    let blocks = blocks.get(..count).ok_or(Refused::NoMemory)?;
    let handed = blocks
        .iter()
        .fold(0u64, |n, b| n.saturating_add(bytes_of(b.bits)));
    if lost > handed / MOST_LOST {
        say!("columen: STOP {lost} bytes of free memory fit in no block");
        return Err(Refused::Lost(lost));
    }
    let Some((first, rest)) = blocks.split_first() else {
        say!("columen: STOP no free memory");
        return Err(Refused::NoMemory);
    };
    let header = |n: usize| {
        u64::try_from(n)
            .ok()
            .and_then(|n| n.checked_mul(HEADER_BYTES))
            .and_then(|o| headers.raw().checked_add(o))
            .and_then(Phys::new)
            .ok_or(Refused::NoMemory)
    };
    let mut more = [MoreMemory {
        header: headers,
        base: headers,
        bits: 0,
    }; MOST_BLOCKS];
    for (n, (place, block)) in more.iter_mut().zip(rest).enumerate() {
        *place = MoreMemory {
            header: header(n.saturating_add(5))?,
            base: Phys::new(block.base).ok_or(Refused::NoMemory)?,
            bits: block.bits,
        };
    }
    let more = more.get(..rest.len()).ok_or(Refused::NoMemory)?;
    // The headers of the device ranges come after those of the blocks.
    let mut device_memory = [DeviceMemory {
        header: headers,
        base: headers,
        bits: 0,
    }; handed::MOST_RANGES];
    for (n, (place, range)) in device_memory
        .iter_mut()
        .zip(found.handed.ranges())
        .enumerate()
    {
        *place = DeviceMemory {
            header: header(n.saturating_add(MOST_BLOCKS).saturating_add(8))?,
            base: Phys::new(range.base).ok_or(Refused::NoMemory)?,
            bits: range.bits,
        };
    }
    let device_memory = device_memory
        .get(..found.handed.ranges().len())
        .ok_or(Refused::NoMemory)?;

    // The key.
    // The processor's entropy source itself where it has one, its
    // generator otherwise; each number checked against every one
    // before it. Four: two for the kernel's key and, drawn after
    // them, two for the root task's seed.
    let mut from_seed = found.source.is_some();
    let mut random = [0u64; 4];
    for n in 0..random.len() {
        let before = random.get(..n).unwrap_or(&[]);
        let seed = if found.source.is_some() {
            drawn(|| p.seed(), before)
        } else {
            None
        };
        let got = match seed {
            Some(r) => Some(r),
            None => {
                from_seed = false;
                if found.generator.is_some() {
                    drawn(|| p.random(), before)
                } else {
                    None
                }
            }
        };
        // A processor with neither, on a machine that says so: the
        // firmware's bytes are all there is, and the line below says
        // it on every boot.
        let r = match got {
            Some(r) => r,
            None if alone => 0,
            None => {
                say!("columen: STOP the processor gives no random numbers");
                return Err(Refused::NoRandom);
            }
        };
        if let Some(word) = random.get_mut(n) {
            *word = r;
        }
    }
    let [key_0, key_1, task_0, task_1] = random;
    let keyed_at = p.time();
    let ([s0, s1, s2, s3], [entered, mapped_at]) = (found.seeds.kernel, found.times);
    let keys = Keys::new(
        key_0 ^ s0 ^ s2.rotate_left(32) ^ stir(entered ^ stir(mapped_at)),
        key_1 ^ s1 ^ s3.rotate_left(32) ^ stir(keyed_at ^ stir(entered.rotate_left(32))),
    );
    // The root task's seed: the other half of the firmware's bytes
    // and the two numbers drawn for it. Nothing that went into the
    // key goes into it, the times of the boot's steps included
    // (review finding C-H3-2).
    let [t0, t1, t2, t3] = found.seeds.task;
    let seed = [
        t0 ^ task_0,
        t1 ^ task_1,
        t2 ^ stir(task_0.rotate_left(32)),
        t3 ^ stir(!task_1),
    ];
    say!(
        "columen: key from: {}{}, {}, the times of three steps",
        if alone { "" } else { "the processor's " },
        match (found.source, found.generator) {
            (Some(name), _) if from_seed => name,
            (_, Some(name)) => name,
            _ => "NOTHING of the processor's",
        },
        if found.seeds.given {
            "the firmware's random bytes"
        } else {
            "NO random bytes from the firmware"
        }
    );

    // The kernel proper. Its memory reaches what was free at boot
    // and nothing else. Where every address space has the kernel's
    // half, its words are copied to a page of that memory first: the
    // tables themselves stay out of its reach. Written once; every
    // top table made later is copied from it.
    let mut mem = Ram::new(found.words, found.free);
    if let Some(template) = template {
        half(&mut mem, template, log)?;
        mem.seal(template.raw(), PAGE);
    }
    let boot = Boot {
        root_header: header(0)?,
        root_body,
        root_slot_bits: ROOT_SLOT_BITS,
        untyped_header: header(1)?,
        untyped_base: Phys::new(first.base).ok_or(Refused::NoMemory)?,
        untyped_bits: first.bits,
        more,
        controls: Some([header(2)?, header(3)?]),
        sched_control: Some(header(4)?),
        devices: device_memory,
        cores: Some(core_memory(core_base)),
        kernel_half: template,
        // After the headers of the blocks, before those of the
        // device ranges.
        irq_control: Some(header(MOST_BLOCKS.saturating_add(5))?),
        // The header after it: the three before those of the device
        // ranges are nobody else's.
        published: match rate_page {
            None => None,
            Some(page) => Some(columen_core::Published {
                header: header(MOST_BLOCKS.saturating_add(6))?,
                page,
            }),
        },
        // And the last of those, for a machine with I/O ports: a
        // capability to what is not there would only fail at its first
        // use.
        io_ports: match found.ports {
            true => Some(header(MOST_BLOCKS.saturating_add(7))?),
            false => None,
        },
        groups: group_base.map(|base| Groups {
            base,
            count: places,
        }),
        owned: found.fenced,
    };
    let mut told = NOTHING_TOLD;
    tell(
        &mut told,
        (found.processors, found.boot_core),
        found.handed,
        (found.time_hz, found.task),
        &boot,
        blocks,
        lost,
    )?;
    if told.free_slots.0 >= told.free_slots.1 {
        say!("columen: STOP the root task's first table has no room for the devices' ranges");
        return Err(Refused::NoMemory);
    }
    (told.taken, told.taken_count) = (notes.taken, notes.count);
    const _: () = assert!(BOOT_UNTYPED_INDEX == 2);
    // What a run past a budget costs its thread at most: no less than
    // what the kernel's own longest step can add to one here.
    // A timer that is set for later than a budget's end adds as much.
    let most_owed = match (found.time_hz, Phys::new(first.base)) {
        (Some(hz), Some(base)) if bytes_of(first.bits) >= columen_abi::ZERO_STEP => {
            let step = step_takes(p, &mut mem, base).map_err(Refused::Kernel)?;
            let most = (MOST_OWED_MICROS.saturating_mul(hz) / 1_000_000)
                .max(MOST_OWED_STEPS.saturating_mul(step))
                .saturating_add(found.least);
            say!("columen: a step of zeroing takes {step} counts; a run past a budget costs {most} at most");
            Some(most)
        }
        _ => None,
    };
    #[cfg(feature = "checking")]
    let sweeps_from = {
        let mut from: SweepsFrom = [0; 256];
        let mut to = from.iter_mut();
        for at in boot.headers() {
            // More than there is room for is a machine the checking
            // build does not know.
            *to.next().ok_or(Refused::NoMemory)? = at.raw();
        }
        from
    };
    let (mut kernel, root) = Kernel::boot(mem, keys, boot).map_err(|f| {
        say!("columen: STOP the kernel refused its boot: {f:?}");
        Refused::Kernel(f)
    })?;
    if let Some(most) = most_owed {
        kernel.owe_at_most(most);
    }
    // The rate page says its rate from here on: written once now,
    // and again only when the counter itself has jumped.
    if let Some(rate) = rate {
        let words = rate.words();
        let after = words.get(1..).unwrap_or(&[]);
        if let Err(stop) = kernel.publish(after) {
            say!("columen: STOP the rate page could not be written: {stop:?}");
            return Err(Refused::NoMemory);
        }
    }
    // The core that boots starts here, before it does anything else
    // with the kernel, and every other core when it is started.
    kernel.start_core(u32::from(found.boot_core)).map_err(|f| {
        say!("columen: STOP the boot core could not start: {f:?}");
        Refused::Kernel(f)
    })?;
    say!(
        "columen: kernel took {} KiB; {} blocks, {} MiB to the root task, {} KiB in none",
        taken_bytes >> 10,
        count,
        handed >> 20,
        lost >> 10
    );
    Ok(Made {
        kernel,
        root,
        seed,
        told,
        taken: taken_bytes,
        blocks: count,
        handed,
        lost,
        from_seed,
        #[cfg(feature = "checking")]
        sweeps_from,
    })
}
