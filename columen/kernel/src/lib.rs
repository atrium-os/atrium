//! Columen's kernel as a program: what it does from the loader's
//! jump on (hardware layer design §4).
//!
//! All of it is safe code over the hardware layer's traits. The
//! image crate supplies the entry point and a [`Platform`] made of
//! the architecture crate's primitives; the tests here supply one
//! made of arrays, and run the same boot.
//!
//! The boot either reaches the end or stops with a reason that has
//! been written to the serial port. There is no path on which the
//! kernel goes on with something it could not check.
#![no_std]

use columen_abi::boot::{self as told, left, Memory, Processor, Taken, Why};
use columen_core::{
    Boot, CoreMemory, DeviceMemory, Fault, Groups, Header, Kernel, Keys, MoreMemory, Owned, Phys,
    BOOT_UNTYPED_INDEX, HEADER_BYTES, MAX_UNTYPED_BITS, RECORD_FULL, SLOT_BYTES,
};
use columen_hal::acpi::{self, ConfigSpaces, Iommus, Processors, Root};
use columen_hal::devices;
use columen_hal::handover::{self, Handover};
use columen_hal::memory::{self, Block, Free, PAGE};
use columen_hal::ram::{Firmware, Ram, Windowed, Words};
use columen_hal::time;
use columen_hal::x86_64::amdvi;
use columen_hal::x86_64::apic;
use columen_hal::x86_64::extended::{self, Extended};
use columen_hal::x86_64::features::{self, control};
use columen_hal::x86_64::ioapic;
use columen_hal::x86_64::legacy;
use columen_hal::x86_64::paging;
use columen_hal::x86_64::ports::Kept;
use columen_hal::x86_64::syscall;
use columen_hal::x86_64::HANDLER_VECTORS;
use core::cell::RefCell;
use core::fmt::Write;

pub mod call;
pub mod first;
pub mod given;
pub mod handed;
pub mod iommu;
pub mod others;
pub mod own;
pub mod trap;
pub mod window;

/// What the kernel needs of the machine it runs on, beyond memory.
pub trait Platform: Extended {
    /// Physical memory by word.
    type Words: Words + Clone;
    /// The registers of devices, through the kernel's device region.
    type Raw: devices::Raw;
    /// The way to them. Called once, after the boot has mapped the
    /// device region and looked at it, and never if nothing is
    /// mapped there.
    fn devices(&mut self) -> Self::Raw;
    /// Whether this build runs on a machine without an IOMMU, where
    /// every device that may start transfers writes where it likes:
    /// an emulator's, and said with every boot. The kernel proper is
    /// never built so. A machine that has one gets it started
    /// whatever this says.
    fn without_iommu(&self) -> bool {
        false
    }
    /// Set the two old interrupt controllers up and mask every line
    /// of both (`columen_hal::x86_64::legacy::quiet`): what the mask of each
    /// reads afterwards.
    fn old_controllers(&mut self) -> [u8; 2];
    /// Whether this processor takes interrupts now. It must not
    /// while the kernel boots: what a device's interrupt may do is
    /// not judged until every IOMMU has answered (review finding
    /// C-H5-26).
    fn interrupts_on(&self) -> bool;
    /// For a test image alone: the vector to which pins 16 to 23 of
    /// the first I/O interrupt controller are unmasked once the
    /// IOMMUs are on and have answered, so that a device's pin
    /// interrupt is seen to be refused. The kernel proper uses no
    /// pin and says `None`.
    fn opened_pins(&self) -> Option<u8> {
        None
    }
    /// Physical memory, below the bound the loader mapped.
    fn words(&self) -> Self::Words;
    /// How many bytes of physical memory can be reached.
    fn direct(&self) -> u64;
    /// The word at a physical address, a multiple of 8, read through
    /// the window ([`paging::WINDOW`]). The boot asks only for words
    /// of pages it has mapped there.
    fn through_window(&self, at: u64) -> u64;
    /// What the processor says of itself.
    fn cpuid(&self, leaf: u32, subleaf: u32) -> [u32; 4];
    /// A random number from the processor's generator (`RDRAND`), if
    /// one is ready. Called only when the processor says it has it.
    fn random(&mut self) -> Option<u64>;
    /// A number from the processor's entropy source itself
    /// (`RDSEED`), if one is ready. Called only when the processor
    /// says it has it.
    fn seed(&mut self) -> Option<u64> {
        None
    }
    /// The processor's count of time, for what little it adds to the
    /// key: when exactly each step of the boot happened.
    fn time(&self) -> u64 {
        0
    }
    /// Load the loaded top table again.
    fn reload_root(&mut self);
    /// Where the entry code of an interrupt table's vector is.
    fn entry(&self, vector: u8) -> u64;
    /// Tell the processor of its tables: the segment table at
    /// `segments`, with the task state segment it names, and the
    /// interrupt table at `interrupts`. From here on a fault is an
    /// entry and not a reset.
    fn load_tables(&mut self, segments: u64, interrupts: u64);
    /// Where the entry code of `SYSCALL` is, from 64-bit code and
    /// from 32-bit code.
    fn calls(&self) -> syscall::Entries;
    /// The features this build runs without. Empty for the kernel
    /// proper; a smoke build for an emulator names what the emulator
    /// lacks, and the boot says so on every run.
    fn waived(&self) -> &'static [features::Feature] {
        &[]
    }
    /// From now on this core reads its time counter by `RDTSCP`
    /// and not between two `LFENCE`s: on it `LFENCE` does not
    /// order ([`Fence::Other`]). Every core finds that out for
    /// itself.
    fn order_otherwise(&mut self) {}
    /// What a model-specific register holds, or `None` where the
    /// processor refuses the read (it has none, or a hypervisor
    /// does not let it be read): a fault the kernel goes on from
    /// ([`trap::Places::registers`]). Asked only once the kernel's
    /// interrupt table is loaded.
    /// A platform that cannot go on from the fault says `None`
    /// to everything, which is the default.
    fn msr_if_there(&self, number: u32) -> Option<u64> {
        let _ = number;
        None
    }
    /// Write one of the registers the kernel may write and be
    /// refused, or `false` where the processor refuses the write.
    ///
    /// The register is one of a closed list (review finding C-K-3):
    ///
    /// ```
    /// fn set<P: columen_kernel::Platform>(p: &mut P) -> bool {
    ///     p.set_msr_if_taken(columen_hal::x86_64::features::Refusable::FenceSetting, 0)
    /// }
    /// ```
    ///
    /// and no number stands in for one, the entry of `SYSCALL` here:
    ///
    /// ```compile_fail,E0308
    /// fn set<P: columen_kernel::Platform>(p: &mut P) -> bool {
    ///     p.set_msr_if_taken(0xc000_0082_u32, 0)
    /// }
    /// ```
    fn set_msr_if_taken(&mut self, which: features::Refusable, value: u64) -> bool {
        let _ = (which, value);
        false
    }
    /// Whether the boot sets one page aside for the image's own
    /// tests. Never in the kernel proper.
    fn spare(&self) -> bool {
        false
    }
    /// The power management timer's count, read at `port`, or none
    /// where the platform reads no ports.
    fn power_timer(&mut self, port: u16) -> Option<u32> {
        let _ = port;
        None
    }
    /// The processor's time counter, for measuring its rate. Apart
    /// from [`Platform::time`], which is read at fixed places for
    /// the key.
    fn counter(&mut self) -> u64 {
        0
    }
    /// How many pages the image wants for what all cores share, and
    /// how many for each core's own state. The boot takes them
    /// before the kernel proper is given any memory and says where
    /// they are ([`Facts::shared`], [`Facts::locals`]); it writes
    /// nothing there.
    fn state(&self) -> (u64, u64) {
        (0, 0)
    }
    /// Empty this processor's caches, writing back what they hold.
    /// Asked only around a change of how memory is cached, on a
    /// processor that is being started.
    fn flush_caches(&mut self) {}
}

/// How many looks at the power management timer one wait of the
/// rate's measurement may take: ten times what 50 ms take where a
/// look is fastest. A timer that stands costs this many, six times.
pub const TIMER_LOOKS: u32 = 1 << 21;

/// How often the time counter is read at most while a timer that
/// counts down is measured against it: the wait has an end on a
/// counter that stands still too.
pub const ONCE_LOOKS: u32 = 1 << 28;
/// How many readings of that timer are made to find how short one
/// can be, and how many at most to get one that short.
pub const ONCE_TRIES: u32 = 16;
/// Within one part in how many three measurements of that timer
/// must agree.
pub const ONCE_AGREE: u64 = 1024;
/// How often three measurements are made at most before the boot
/// gives up: one that was interrupted by a hypervisor is made again.
pub const ONCE_ROUNDS: u32 = 4;
/// The longest one measurement of that timer waits, as a part of a
/// second: a tenth. A machine whose readings are so slow that the
/// wait would be longer is measured over this much, and its
/// measurements agree or the boot says they do not; a boot is not
/// made seconds longer, silently, by a host that is slow (review
/// finding C-T-13). In a tenth of a second a timer of fewer than
/// forty thousand million counts a second does not run down.
pub const ONCE_MOST: u64 = 10;

/// How this processor keeps a reading of its time counter in its
/// place among the instructions around it ([`fence`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fence {
    /// `LFENCE` orders on this processor by its architecture: an
    /// Intel processor, whose maker says so.
    Always,
    /// The processor says that its `LFENCE` always orders.
    Says,
    /// It did not say so; the register that makes it order was
    /// written, and holds.
    Set,
    /// Nothing says that it orders and nothing was made to: the
    /// register did not hold, or it is not written here (under a
    /// hypervisor, which may refuse it with a fault; on a processor
    /// too old to have it; on one of a maker the kernel does not
    /// know). The counter is read by `RDTSCP`, which waits for what
    /// came before it whoever made the processor, and the kernel's
    /// other uses of `LFENCE` rest on nothing that was checked.
    Other,
}

/// The register of an AMD processor that has the bit which makes
/// `LFENCE` wait for the instructions before it, and the bit.
pub const DE_CFG: u32 = 0xc001_1029;
/// See [`DE_CFG`].
pub const DE_CFG_LFENCE: u64 = 1 << 1;

/// Find out whether `LFENCE` orders on this processor, and make it
/// where it does not yet (review finding C-T-15): the kernel reads
/// its time counter between two of them. On an AMD or Hygon
/// processor `LFENCE` orders only where CPUID 0x8000_0021 says it
/// always does or bit 1 of [`DE_CFG`] is set; the register is
/// written only on such a processor that does not say so, has the
/// register (family 10h on) and runs under no hypervisor, and is
/// read back. A hypervisor may answer the write with a fault, and
/// the kernel has no access to a register that survives one: there
/// the counter is read the other way. So it is on a processor of
/// any maker but Intel, AMD and Hygon: only Intel says that
/// `LFENCE` always orders. `read` and `write` are that register's.
/// Every processor does this for itself.
pub fn fence(
    cpuid: impl Fn(u32, u32) -> [u32; 4],
    read: impl Fn() -> Option<u64>,
    mut write: impl FnMut(u64) -> bool,
) -> Fence {
    let [_, b, c, d] = cpuid(0, 0);
    let named = |name: &[u8; 12]| {
        let word = |at: usize| {
            name.get(at..at.saturating_add(4))
                .and_then(|four| <[u8; 4]>::try_from(four).ok())
                .map(u32::from_le_bytes)
        };
        (word(0), word(4), word(8)) == (Some(b), Some(d), Some(c))
    };
    if named(b"GenuineIntel") {
        return Fence::Always;
    }
    if !named(b"AuthenticAMD") && !named(b"HygonGenuine") {
        return Fence::Other;
    }
    let [highest, ..] = cpuid(0x8000_0000, 0);
    if highest >= 0x8000_0021
        && cpuid(0x8000_0021, 0)
            .first()
            .is_some_and(|a| a & 1 << 2 != 0)
    {
        return Fence::Says;
    }
    // The register is there from family 10h on, and a hypervisor
    // may refuse it on any: the read and the write are ones the
    // kernel goes on from when the processor refuses them
    // ([`Platform::msr_if_there`]).
    let Some(held) = read() else {
        return Fence::Other;
    };
    if held & DE_CFG_LFENCE != 0 {
        return Fence::Set;
    }
    if write(held | DE_CFG_LFENCE) && read().is_some_and(|now| now & DE_CFG_LFENCE != 0) {
        Fence::Set
    } else {
        Fence::Other
    }
}

/// [`fence`] on a platform, which is told where the counter must be
/// read another way ([`Platform::order_otherwise`]).
pub fn fenced<P: Platform>(p: &mut P) -> Fence {
    let cell = core::cell::RefCell::new(&mut *p);
    let how = fence(
        |leaf, subleaf| cell.borrow().cpuid(leaf, subleaf),
        || cell.borrow().msr_if_there(DE_CFG),
        |value| {
            cell.borrow_mut()
                .set_msr_if_taken(features::Refusable::FenceSetting, value)
        },
    );
    if how == Fence::Other {
        p.order_otherwise();
    }
    how
}

/// The bit of the register [`features::Refusable::SecretTiming`] that
/// makes the instructions on Intel's list take a time that does not
/// depend on their data (`DOITM`).
pub const SECRET_TIMING: u64 = 1;
/// Where an Intel processor says that it has that register: bit 12 of
/// `IA32_ARCH_CAPABILITIES`, which is there where CPUID leaf 7 says
/// so (EDX bit 29).
const ARCH_CAPABILITIES: u32 = 0x10a;

/// Whether the time an instruction takes tells of the data it worked
/// on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Timing {
    /// The processor has no such setting: its maker says nothing, or
    /// that the listed instructions never do.
    NoSetting,
    /// It has, and it is set to say nothing of the data.
    Set,
    /// It has, and did not take it (as a hypervisor may answer).
    Refused,
}

/// Have the processor take the same time over the same instructions
/// whatever the data, for everything that runs on it, where that is a
/// setting (the note on vector registers, §6): a program that handles
/// secrets cannot turn it on for itself, and could not be told apart
/// from one that need not. Every processor does this for itself; the
/// kernel goes on where it is refused and says so.
pub fn secret_timing<P: Platform>(p: &mut P) -> Timing {
    let [highest, ..] = p.cpuid(0, 0);
    let [.., seventh] = if highest >= 7 { p.cpuid(7, 0) } else { [0; 4] };
    if seventh & 1 << 29 == 0
        || !p
            .msr_if_there(ARCH_CAPABILITIES)
            .is_some_and(|says| says & 1 << 12 != 0)
    {
        return Timing::NoSetting;
    }
    let register = features::Refusable::SecretTiming;
    let Some(held) = p.msr_if_there(register.number()) else {
        return Timing::Refused;
    };
    if held & SECRET_TIMING == 0 && !p.set_msr_if_taken(register, held | SECRET_TIMING) {
        return Timing::Refused;
    }
    match p.msr_if_there(register.number()) {
        Some(now) if now & SECRET_TIMING != 0 => Timing::Set,
        _ => Timing::Refused,
    }
}

/// Tell programs what the processors have in common, in the rate page
/// ([`columen_abi::processors`]): once, when every processor that will
/// run does, with the boot processor's and theirs already put
/// together in `can`. Without a rate page there is nowhere to say it,
/// and programs do without.
///
/// # Errors
/// What [`Kernel::publish`] refuses.
pub fn tell_processors<W: Words>(
    booted: &mut Booted<W>,
    cpuid: impl Fn(u32, u32) -> [u32; 4],
    can: u64,
) -> Result<columen_abi::processors::Processors, columen_core::Stop> {
    let told = columen_hal::x86_64::common::told(cpuid, can, booted.facts.extended.mask);
    if booted.kernel.published()?.is_some() {
        let from = u64::try_from(columen_abi::processors::AT).unwrap_or(0);
        booted.kernel.publish_from(from, &told.words())?;
    }
    Ok(told)
}

/// Set the core's timer to interrupt at the kernel's vector, with no
/// count yet: by a count of the time counter, or `once`, by a count
/// that runs down.
///
/// # Errors
/// What the controller did not take.
pub fn timer_on<P: Platform>(p: &mut P, once: bool) -> Result<(), apic::Refused> {
    if once {
        return apic::timer_once(p, columen_hal::x86_64::TIMER_VECTOR, false);
    }
    apic::timer(p, columen_hal::x86_64::TIMER_VECTOR)?;
    // The write that chose the mode is not one the processor waits
    // for: an instruction that it does wait for stands between it
    // and the first count that is written (C-T-7).
    let _ = p.cpuid(0, 0);
    Ok(())
}

/// One reading of a timer that counts down, between two readings of
/// the time counter: the counter before, the counter after, and the
/// timer's count.
fn once_look<P: Platform>(p: &mut P) -> (u64, u64, u32) {
    let before = p.time();
    let count = u32::try_from(p.msr(apic::msr::CURRENT)).unwrap_or(0);
    (before, p.time(), count)
}

/// A reading that took no longer than `tight` counts of the time
/// counter, the first of [`ONCE_TRIES`] at most: one that a
/// hypervisor, or an emulator's own work, came into the middle of
/// says little of when the timer had that count.
fn once_tight<P: Platform>(p: &mut P, tight: u64) -> Option<(u64, u64, u32)> {
    (0..ONCE_TRIES)
        .map(|_| once_look(p))
        .find(|(before, after, _)| after.wrapping_sub(*before) <= tight)
}

/// One measurement of a timer that counts down against a time
/// counter that makes `hz` counts a second, with the timer masked
/// ([`apic::once_rate`]). The timer is read at each end between two
/// readings of the counter, and only readings as short as twice the
/// shortest of [`ONCE_TRIES`] count. The counts the timer made
/// between its two readings are set against the least the counter
/// can have made between them (from after the first to before the
/// second), so that the rate comes out higher, never lower: a timer
/// set by it is late, never early. It is too high by no more than
/// the two readings took of the whole, and the whole is a hundredth
/// of a second or, on a machine whose readings are slow, as long as
/// makes that a quarter of what two measurements may differ by
/// ([`ONCE_AGREE`]): on an emulated machine a reading took up to a
/// five-hundredth of the old fixed window, and processors were left
/// out for it (review finding C-F-4). The whole is never longer than
/// one part in [`ONCE_MOST`] of a second. `None` for a timer that
/// ran down or did not count, or where no reading was short.
fn once_measure<P: Platform>(p: &mut P, hz: u64) -> Option<u64> {
    p.set_msr(apic::msr::INITIAL, u64::from(u32::MAX));
    let shortest = (0..ONCE_TRIES)
        .map(|_| once_look(p))
        .map(|(before, after, _)| after.wrapping_sub(before))
        .min()?;
    let tight = shortest.saturating_mul(2).max(1);
    let span = (hz / 100)
        .max(tight.saturating_mul(ONCE_AGREE).saturating_mul(8))
        .min(hz / ONCE_MOST)
        .max(1);
    let first = once_tight(p, tight);
    let mut last = None;
    if let Some((_, from, _)) = first {
        for _ in 0..ONCE_LOOKS {
            if p.time().wrapping_sub(from) >= span {
                last = once_tight(p, tight);
                break;
            }
            core::hint::spin_loop();
        }
    }
    p.set_msr(apic::msr::INITIAL, 0);
    let ((_, from, high), (to, _, low)) = (first?, last?);
    if low == 0 {
        return None;
    }
    apic::once_rate(high.wrapping_sub(low), to.wrapping_sub(from)).map(core::num::NonZeroU64::get)
}

/// Whether two rates are within one part in [`ONCE_AGREE`].
fn once_agree(a: u64, b: u64) -> bool {
    a.abs_diff(b)
        .checked_mul(ONCE_AGREE)
        .is_some_and(|scaled| scaled <= a.max(b))
}

/// The rate of a timer that counts down, measured three times on
/// the boot processor. The highest of three that agree, so that a
/// timer set by it is late and not early (review finding C-T-9). A
/// measurement that a hypervisor took the processor away in the
/// middle of does not agree with the others: three are made again,
/// [`ONCE_ROUNDS`] times at most. `None` where none of those rounds
/// agrees, or a measurement says nothing.
///
/// # Errors
/// What the controller did not take.
pub fn once_measured<P: Platform>(
    p: &mut P,
    hz: u64,
) -> Result<Option<core::num::NonZeroU64>, apic::Refused> {
    apic::timer_once(p, columen_hal::x86_64::TIMER_VECTOR, true)?;
    for _ in 0..ONCE_ROUNDS {
        let mut rates = [0u64; 3];
        for rate in &mut rates {
            match once_measure(p, hz) {
                Some(measured) => *rate = measured,
                None => return Ok(None),
            }
        }
        let (low, high) = rates
            .iter()
            .fold((u64::MAX, 0), |(low, high), r| (low.min(*r), high.max(*r)));
        if once_agree(low, high) {
            return Ok(core::num::NonZeroU64::new(high));
        }
    }
    Ok(None)
}

/// Whether this processor's timer counts down at the rate the boot
/// processor measured: one measurement, again where it does not
/// agree, [`ONCE_ROUNDS`] times at most. The timers of one machine
/// count from one clock; this is what says so of this machine. Where
/// none agrees, the answer is the last rate measured (0 for a
/// measurement that said nothing), for the boot to say.
///
/// # Errors
/// What the controller did not take.
pub fn once_alike<P: Platform>(
    p: &mut P,
    hz: u64,
    rate: core::num::NonZeroU64,
) -> Result<Result<(), u64>, apic::Refused> {
    apic::timer_once(p, columen_hal::x86_64::TIMER_VECTOR, true)?;
    let mut last = 0;
    for _ in 0..ONCE_ROUNDS {
        last = once_measure(p, hz).unwrap_or(0);
        if last != 0 && once_agree(last, rate.get()) {
            return Ok(Ok(()));
        }
    }
    Ok(Err(last))
}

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
/// The most ranges of the kernel's own device registers.
const MOST_OWNED: usize = 32;
/// The registers of an AMD IOMMU: 512 KiB.
const IOMMU_REGISTERS: u64 = 1 << 19;

/// Why the kernel stopped while booting.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stopped {
    /// The processor lacks features.
    Features(features::Missing),
    /// The processor that boots is not in the firmware's list: its
    /// number at its interrupt controller.
    NotListed(u32),
    /// A control register did not take its value.
    Control(control::Refused),
    /// The floating-point and vector registers could not be turned
    /// on.
    Extended(extended::Refused),
    /// The registers of the ways into the kernel did not take their
    /// values.
    Calls(syscall::Refused),
    /// What the loader handed over is not as it must be.
    Handover(handover::Error),
    /// The loader and the image crate do not agree on how much
    /// memory is mapped.
    DirectMap,
    /// The page tables could not be reached.
    Tables,
    /// The memory map could not be used.
    Map(memory::Error),
    /// The firmware's tables could not be used.
    Firmware(acpi::Error),
    /// Not enough free memory for the kernel's own objects.
    NoMemory,
    /// Too much free memory would be handed to nobody: this many
    /// bytes.
    Lost(u64),
    /// No random numbers.
    NoRandom,
    /// The kernel proper refused its boot.
    Kernel(Fault),
    /// The processor's interrupt controller could not be turned on.
    Controller(apic::Refused),
    /// The processor's timer counts down, and how fast could not be
    /// measured: the time counter's rate is not known, or three
    /// measurements did not agree.
    NoTimer,
    /// The processor does not say how many bits an address of
    /// memory has, or says what cannot be.
    Width,
    /// The firmware names no IOMMU.
    NoIommu,
    /// The IOMMUs could not be used.
    Iommu(iommu::Why),
    /// A pin of an I/O interrupt controller is not known to be
    /// masked.
    Pins(ioapic::Refused),
    /// A line of the two old interrupt controllers is not known to
    /// be masked: what the mask of each reads.
    OldControllers([u8; 2]),
    /// The boot core takes interrupts while the kernel boots.
    InterruptsOn,
}

/// What a boot that reached its end made.
#[derive(Debug)]
pub struct Booted<W: Words> {
    /// The kernel.
    pub kernel: Kernel<Ram<W>>,
    /// The root task's CNode.
    pub root: Header,
    /// Random words for the root task. They share no input with the
    /// kernel's key.
    pub seed: [u64; 4],
    /// What was decided on the way, for the log and for tests.
    pub facts: Facts,
    /// What the root task will be told.
    pub told: Told,
    /// Where a sweep of the kernel's state begins.
    #[cfg(feature = "checking")]
    pub sweeps_from: SweepsFrom,
}

/// Where the headers of the objects made at boot are, 0 for none.
#[cfg(feature = "checking")]
pub type SweepsFrom = [u64; 256];

/// The time counter began again below what the kernel had counted
/// (the machine slept and its counter was not kept): the core that
/// finds it, with the kernel's lock and before any other core reads
/// the time, adds the difference to its counter from now on and
/// writes the rate page again with it, so that a program's
/// nanoseconds go on from where they were (kernel design §8.1;
/// review finding C-T-8). The time the machine slept is not counted.
/// Returns what every other core is to be given
/// ([`columen_hal::x86_64::Machine::set_offset`]) before it reads
/// the time. A counter that did not fall changes nothing.
///
/// `last` is the kernel's count of time
/// ([`columen_hal::x86_64::Machine::time`]) read as the last act
/// before the sleep, after every other core was stopped: programs
/// read the counter with no trap, so one may have seen a count past
/// what the kernel was last told, and time goes on from the later of
/// the two (review finding C-T-12). Each other core's counter began
/// again on its own: it is started as at boot, with the check of its
/// counter against this core's, before it is given the offset.
///
/// # Errors
/// What [`Kernel::publish`] refuses: the page is gone only if
/// its header was wiped.
pub fn jumped<W: Words, C: columen_hal::x86_64::Cpu>(
    booted: &mut Booted<W>,
    hw: &mut columen_hal::x86_64::Machine<C>,
    last: u64,
) -> Result<u64, columen_core::Stop> {
    // The counter began again, and what is added to it with it: the
    // core watches the register from what it holds now.
    if hw.counter_watched() {
        hw.watch_counter();
    }
    let (had, has) = (booted.kernel.now().max(last), hw.time());
    booted.kernel.advance(had);
    if has >= had {
        return Ok(hw.offset());
    }
    let offset = hw.offset().saturating_add(had.saturating_sub(has));
    hw.set_offset(offset);
    let rate = booted
        .facts
        .time
        .and_then(|(hz, _)| columen_abi::rate::Rate::of(hz));
    if let Some(rate) = rate {
        let words = columen_abi::rate::Rate { offset, ..rate }.words();
        booted.kernel.publish(words.get(1..).unwrap_or(&[]))?;
    }
    Ok(offset)
}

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
    /// The slot of the capability to the I/O ports.
    pub io_ports: u32,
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
}

/// The numbers of a boot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Facts {
    /// The IOMMUs that were started, with every device blocked; none
    /// on a machine a build for an emulator runs on without one.
    pub started: Option<iommu::Started>,
    /// Bytes of free memory in the firmware's map.
    pub free: u64,
    /// Bytes the kernel took for its own objects.
    pub taken: u64,
    /// Blocks of memory handed to the root task.
    pub blocks: usize,
    /// Bytes in them.
    pub handed: u64,
    /// Bytes of free memory in no block.
    pub lost: u64,
    /// Processors the firmware lists.
    pub processors: usize,
    /// IOMMUs the firmware lists.
    pub iommus: usize,
    /// Ranges of PCI configuration space.
    pub config_spaces: usize,
    /// Whether the firmware gave random bytes.
    pub seeded: bool,
    /// Whether all of the processor's numbers came from its entropy
    /// source and not its generator.
    pub from_seed: bool,
    /// Where the first frame of the boot core's stack for calls and
    /// traps ends, which the image goes on to run on.
    pub stack: u64,
    /// The address of the word above it that the image keeps.
    pub kept: u64,
    /// The physical address of that stack's lowest page; it has
    /// [`paging::CALL_PAGES`] pages.
    pub stack_memory: u64,
    /// Where the processor enters at `SYSCALL`.
    pub calls: syscall::Entries,
    /// The boot core's page of tables as the kernel reaches it: the
    /// base the call entry exchanges GS for.
    pub page: u64,
    /// Pages mapped in the kernel's own region: every core's stacks
    /// and the interrupt table.
    pub own: u64,
    /// The floating-point and vector registers that are on, and how
    /// they are saved.
    pub extended: extended::State,
    /// What the processor that boots can do of what programs are
    /// told ([`columen_hal::x86_64::common`]).
    pub can: u64,
    /// Whether the processor can be told to forget what its branch
    /// predictor learned. `false` only where a smoke build waived it.
    pub barrier: bool,
    /// How fast the cores' timers count down against the time
    /// counter ([`apic::once_rate`]), where the processor's timer
    /// cannot be set by a count of that counter. `None` where it can.
    pub once: Option<core::num::NonZeroU64>,
    /// The least time ahead for which a core's timer is set, in
    /// counts of the time counter
    /// ([`columen_hal::x86_64::Setup::least`]).
    pub least: u64,
    /// The I/O ports the kernel keeps for itself: those of every
    /// machine and those the firmware's tables name.
    pub ports: Kept,
    /// The page with the state those registers start in.
    pub first_state: u64,
    /// The pages set aside for a test image, if it asked:
    /// [`own::SPARE_PAGES`] of them.
    pub spare: Option<u64>,
    /// How often the time counter counts in a second, if that is
    /// known, and whether it was measured (true) or the processor
    /// said it.
    pub time: Option<(u64, bool)>,
    /// The number of the core that boots: where the firmware lists
    /// the processor this code runs on.
    pub core: u32,
    /// The pages for what all cores share, as many as the image
    /// asked for ([`Platform::state`]); 0 if it asked for none.
    pub shared: u64,
    /// The pages for each core's own state, core after core; 0 if
    /// the image asked for none.
    pub locals: u64,
    /// The page another processor begins on, below 1 MiB, and the
    /// top table it loads there; `None` if there was no such page
    /// or no room for the table, and no other processor is started.
    pub start: Option<(u64, u64)>,
    /// The physical address of the first core's page of tables;
    /// each core's follows, by its number.
    pub segments: u64,
    /// The physical address of the first core's stacks; each core's
    /// follow, [`paging::STACK_PAGES`] pages each.
    pub stacks: u64,
}

impl Facts {
    /// The page of tables of core `core` as the kernel reaches it:
    /// what [`Facts::page`] is for the core that booted.
    #[must_use]
    pub fn page_of(&self, core: u32) -> Option<u64> {
        u64::from(core)
            .checked_mul(PAGE)
            .and_then(|at| self.segments.checked_add(at))
            .and_then(|at| paging::DIRECT.checked_add(at))
    }

    /// The physical address of the lowest page of core `core`'s
    /// stack for calls: what [`Facts::stack_memory`] is for the core
    /// that booted.
    #[must_use]
    pub fn stack_memory_of(&self, core: u32) -> Option<u64> {
        u64::from(core)
            .checked_mul(paging::STACK_PAGES)
            .and_then(|pages| pages.checked_mul(PAGE))
            .and_then(|at| self.stacks.checked_add(at))
    }
}

/// The page tables as [`paging::drop_low`] needs them: the words of
/// the loaded top table, and no page to hand out.
struct Loaded<'a, W>(W, &'a Free);

impl<W: Words> paging::Pages for Loaded<'_, W> {
    fn page(&mut self) -> Option<u64> {
        None
    }
    fn load(&self, at: u64) -> Option<u64> {
        // A table that is not in mapped memory is not read: there is
        // nothing there to read it through.
        (at.is_multiple_of(8) && self.1.holds(at, 8)).then(|| self.0.load(at))
    }
    fn store(&mut self, at: u64, word: u64) -> Option<()> {
        (at.is_multiple_of(8) && self.1.holds(at, 8)).then(|| self.0.store(at, word))
    }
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

/// The same in times as long as this machine takes to read the time
/// and write the timer, which is most of what that way is on a
/// machine where it is slow. The larger of the two holds.
pub const LEAST_AHEAD_WRITES: u64 = 8;

/// The least time ahead for which a core's timer is set here, in
/// counts of the time counter: from the middle one of a few writes
/// that leave the timer off, since a hypervisor may take the processor
/// in one, and the first is met cold.
fn least_ahead<P: Platform>(p: &mut P, once: bool, hz: u64) -> u64 {
    let register = if once {
        apic::msr::INITIAL
    } else {
        apic::msr::DEADLINE
    };
    let mut took = [0u64; 5];
    for one in &mut took {
        let from = p.time();
        p.set_msr(register, 0);
        *one = p.time().wrapping_sub(from);
    }
    took.sort_unstable();
    let [_, _, middle, ..] = took;
    (LEAST_AHEAD_MICROS.saturating_mul(hz) / 1_000_000)
        .max(LEAST_AHEAD_WRITES.saturating_mul(middle))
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

/// Boot: from the loader's hand-over at physical address `at` to a
/// kernel with its first objects. Every step is written to `log`.
///
/// # Errors
/// [`Stopped`], after a line that says why.
pub fn boot<P: Platform>(
    p: &mut P,
    log: &mut impl Write,
    at: u64,
) -> Result<Booted<P::Words>, Stopped> {
    // Nothing is done about a log that cannot be written: the serial
    // port is an aid, and the kernel does not depend on it.
    macro_rules! say {
        ($($arg:tt)*) => { let _ = writeln!(log, $($arg)*); };
    }
    say!("columen: kernel entered");
    let entered = p.time();

    // 1. The processor.
    let all_missing = features::missing(|leaf, subleaf| p.cpuid(leaf, subleaf));
    // A timer that is set by a count of the time counter is used
    // where the processor has one, and one that counts down where
    // not (review finding C-T-7): neither is asked for.
    let deadline = !all_missing
        .iter()
        .any(|f| f == features::Feature::TscDeadline);
    let missing = all_missing.without(p.waived()).without(&features::UNASKED);
    let barrier = !all_missing.iter().any(|f| f == features::Feature::Barrier);
    for f in all_missing.iter().filter(|f| p.waived().contains(f)) {
        say!(
            "columen: SMOKE BUILD, NOT A KERNEL TO RUN: processor lacks {}, waived",
            f.name()
        );
    }
    if !missing.none() {
        for f in missing.iter() {
            say!("columen: STOP processor lacks {}", f.name());
        }
        return Err(Stopped::Features(missing));
    }
    if let Err(refused) = control::apply(p) {
        say!("columen: STOP control register not as set: {refused:?}");
        return Err(Stopped::Control(refused));
    }
    say!("columen: processor ok, control registers set and read back");
    // The compacted form of saved registers only where the build
    // does not run without it: a build that waives it never uses it.
    let compact = !p.waived().contains(&features::Feature::Xsaves);
    let state = match extended::apply(p, |p, leaf, subleaf| p.cpuid(leaf, subleaf), compact) {
        Ok(state) => state,
        Err(refused) => {
            say!("columen: STOP extended registers not as set: {refused:x?}");
            return Err(Stopped::Extended(refused));
        }
    };
    say!(
        "columen: extended registers on: mask {:#x}, {} bytes saved, {} form",
        state.mask,
        state.bytes,
        if state.compact {
            "compacted"
        } else {
            "standard"
        }
    );

    // 2. What the loader handed over.
    let words = p.words();
    let firmware = Firmware::new(words.clone(), p.direct());
    let h = Handover::read(&firmware, at).map_err(|e| {
        say!("columen: STOP hand-over refused: {e:?}");
        Stopped::Handover(e)
    })?;
    if h.direct != p.direct() {
        say!(
            "columen: STOP direct map is {:#x}, hand-over says {:#x}",
            p.direct(),
            h.direct
        );
        return Err(Stopped::DirectMap);
    }

    // 3. The tables the loader built. Only what the map calls memory
    // is mapped, so only that is read from here on; the kernel's half
    // is looked at entry by entry before anything relies on it, and
    // the loader's own addresses go out.
    let mapped = Free::mapped(h.regions(&firmware)).map_err(|e| {
        say!("columen: STOP memory map refused: {e:?}");
        Stopped::Map(e)
    })?;
    // Memory above what the processor has address bits for is no
    // memory: an entry that names it is a fault where it is used.
    let Some(width) = features::physical_bits(|leaf, subleaf| p.cpuid(leaf, subleaf)) else {
        say!("columen: STOP the processor does not say how many address bits it has");
        return Err(Stopped::Width);
    };
    let above = 1u64.checked_shl(width).unwrap_or(u64::MAX);
    if let Some((base, end)) = mapped.ranges().find(|(_, end)| *end > above) {
        say!(
            "columen: STOP the memory map has memory at {base:#x} to {end:#x}, and the processor has {width} address bits"
        );
        return Err(Stopped::Map(memory::Error::BadRegion));
    }
    let firmware = Firmware::within(words.clone(), p.direct(), mapped.clone());
    let half = paging::check_half(
        &Loaded(words.clone(), &mapped),
        h.root_table,
        |base, bytes| mapped.holds(base, bytes),
    );
    let half = match half {
        Ok(half) => half,
        Err(e) => {
            say!("columen: STOP the loader's page tables are not as they must be: {e:x?}");
            return Err(Stopped::Tables);
        }
    };
    say!(
        "columen: page tables checked: {} tables, {} pages of memory, {} of the image and stack",
        half.tables,
        half.direct,
        half.image
    );
    if half.own != 0 {
        say!("columen: STOP the loader mapped pages where the kernel's own go");
        return Err(Stopped::Tables);
    }
    if paging::drop_low(&mut Loaded(words.clone(), &mapped), h.root_table).is_err() {
        say!("columen: STOP top table not reachable");
        return Err(Stopped::Tables);
    }
    p.reload_root();
    say!("columen: lower half unmapped");
    let mapped_at = p.time();

    // 4. The memory map.
    let stop_map = |e| Stopped::Map(e);
    let mut free = Free::from_regions(h.regions(&firmware)).map_err(|e| {
        say!("columen: STOP memory map refused: {e:?}");
        stop_map(e)
    })?;

    // The root task's file, if the loader carries one, is read where
    // it lies when the first cell is built: it must be memory, and
    // nothing is made there before then.
    let task = match (h.task, h.task_bytes) {
        (0, _) => None,
        (base, bytes) => {
            if !mapped.holds(base, bytes) {
                say!("columen: STOP the root task's file is not in memory");
                return Err(Stopped::Handover(handover::Error::BadField(16)));
            }
            free.keep_out(base, bytes).map_err(stop_map)?;
            Some((base, bytes))
        }
    };

    // 5. The firmware's tables. Where the firmware keeps one outside
    // what its map calls memory, its pages are let into a window to
    // be read, and the window is gone again before anything is made
    // of what was read.
    let stop_firmware = |e| Stopped::Firmware(e);
    let reserved = Free::reserved(h.regions(&firmware)).unwrap_or(Free::none());
    let window = RefCell::new(window::Window::new(
        words.clone(),
        &mapped,
        reserved,
        h.root_table,
    ));
    let found = (|| {
        let firmware = Windowed::new(
            firmware.clone(),
            |page| {
                window
                    .try_borrow_mut()
                    .is_ok_and(|mut w| w.open(&mut free, page))
            },
            |at| p.through_window(at),
        );
        let firmware = &firmware;
        // The registers a table names are let in by no read after
        // it, and stop the boot if one before it was among them: so
        // the tables are read in the order of what they can name
        // (review of 887d188).
        let never = |base: u64, bytes: u64| {
            if window
                .try_borrow_mut()
                .is_ok_and(|mut w| w.never(base, bytes))
            {
                Ok(())
            } else {
                Err(acpi::Error::NotMemory(base))
            }
        };
        let root = Root::find(firmware, h.acpi_root)?;
        let processors = Processors::read(firmware, &root.needed(firmware, b"APIC")?)?;
        for io in processors.io_apics() {
            never(u64::from(io.address), PAGE)?;
        }
        let iommus = match root.table(firmware, b"IVRS")? {
            Some(t) => Some(Iommus::read(firmware, &t)?),
            None => None,
        };
        for unit in iommus.iter().flat_map(|i| i.units()) {
            never(unit.base, IOMMU_REGISTERS)?;
        }
        let config = match root.table(firmware, b"MCFG")? {
            Some(t) => Some(ConfigSpaces::read(firmware, &t)?),
            None => None,
        };
        // The fixed description table last: it names a timer by
        // its port and the ports the kernel keeps, and is read through the same reader, with the
        // registers named above closed to it.
        let (power, ports) = match root.table(firmware, b"FACP")? {
            Some(t) => (
                acpi::PowerTimer::read(firmware, &t)?,
                Kept::read(firmware, &t)?,
            ),
            None => (None, Kept::ALWAYS),
        };
        Ok((processors, config, iommus, (power, ports)))
    })();
    let mut window = window.into_inner();
    // Read or refused, nothing stays mapped there.
    if window.tables().is_some() {
        if !window.close() {
            say!("columen: STOP the window on the firmware's tables could not be taken out");
            return Err(Stopped::Tables);
        }
        p.reload_root();
        say!(
            "columen: {} pages of the firmware's tables were read where its map names no memory",
            window.pages()
        );
    }
    let (processors, config, iommus, (power, ports)) = found.map_err(|e| {
        say!("columen: STOP firmware tables refused: {e:?}");
        stop_firmware(e)
    })?;
    let cores = processors.ids().len();
    if processors.passed_over() != 0 {
        say!(
            "columen: firmware: {} entries with the number that means every processor are passed over",
            processors.passed_over()
        );
    }
    let Ok(core_count @ 1..) = u8::try_from(cores) else {
        say!("columen: STOP no processor listed");
        return Err(Stopped::Firmware(acpi::Error::Missing(*b"APIC")));
    };
    // Which of them this is. The kernel numbers the processors as
    // the firmware lists them, and everything a core has of its own
    // (stacks, tables, state) goes by that number.
    let own_id = features::controller_id(|leaf, subleaf| p.cpuid(leaf, subleaf));
    let listed = processors.ids().iter().position(|id| *id == own_id);
    let Some(boot_core) = listed.and_then(|n| u8::try_from(n).ok()) else {
        say!("columen: STOP the processor that boots has the number {own_id:#x}, and the firmware does not list it");
        return Err(Stopped::NotListed(own_id));
    };
    // How fast the time counter counts: what the processor says,
    // else measured against the power management timer, else not
    // known. Never a guess.
    let said = features::time_hz(|leaf, subleaf| p.cpuid(leaf, subleaf));
    // Under a hypervisor that says it, the hypervisor's word (quirks
    // register, Q-8): it is trusted with everything anyway.
    let hosted = features::hypervisor_hz(|leaf, subleaf| p.cpuid(leaf, subleaf));
    let from_host = said.is_none() && hosted.is_some();
    let said = said.or(hosted);
    let measured = match (said, power) {
        (None, Some(timer)) => {
            struct Two<'a, P>(&'a mut P, u16);
            impl<P: Platform> time::Clocks for Two<'_, P> {
                fn timer(&mut self) -> u32 {
                    self.0.power_timer(self.1).unwrap_or(0)
                }
                fn counter(&mut self) -> u64 {
                    self.0.counter()
                }
            }
            time::measure(&mut Two(&mut *p, timer.port), timer.wide, TIMER_LOOKS)
        }
        _ => None,
    };
    let time_hz = said.or(measured);
    match (said, measured, power) {
        (Some(hz), _, _) if from_host => {
            say!("columen: the time counter counts {hz} times a second, the hypervisor says");
        }
        (Some(hz), _, _) => {
            say!("columen: the time counter counts {hz} times a second, the processor says");
        }
        (None, Some(hz), _) => {
            say!("columen: the time counter counts {hz} times a second, measured against the power management timer");
        }
        (None, None, Some(timer)) => {
            say!(
                "columen: the time counter's rate is not known: the power management timer at port {:#x} gave no two measurements that agree",
                timer.port
            );
        }
        (None, None, None) => {
            say!("columen: the time counter's rate is not known: the processor does not say, and the firmware names no timer read by port");
        }
    }
    // Memory a device may write whatever the kernel does is nobody's.
    for asked in iommus.iter().flat_map(|i| i.asked()) {
        free.keep_out(asked.start, asked.length).map_err(stop_map)?;
    }
    // The registers the kernel drives itself: no memory block and no
    // device's range may lie over them (review of C-H1-1).
    let mut owned = [Owned {
        base: Phys::new(0xfee0_0000).ok_or(Stopped::NoMemory)?,
        bytes: PAGE,
    }; MOST_OWNED];
    let mut owned_count = 1usize;
    let driven =
        devices::Driven::of(config.as_ref(), iommus.as_ref()).with_pins(processors.io_apics());
    let mut reached = [(0u64, 0u64); MOST_OWNED];
    let mut reached_count = 0usize;
    {
        let mut own = |base: u64, bytes: u64| -> Result<(), Stopped> {
            let place = owned.get_mut(owned_count).ok_or(Stopped::NoMemory)?;
            *place = Owned {
                base: Phys::new(base).ok_or(Stopped::Firmware(acpi::Error::NotMemory(base)))?,
                bytes,
            };
            owned_count = owned_count.saturating_add(1);
            Ok(())
        };
        // All of these the kernel reaches through its device region
        // (design point H5-15): the units it drives at every unmap,
        // configuration space, which it reads again whenever a
        // device is given out, and the I/O interrupt controllers,
        // whose pins it masks. One list says which, and is what is
        // mapped there and what an access is held to.
        for (base, bytes) in driven.ranges() {
            let place = reached.get_mut(reached_count).ok_or(Stopped::NoMemory)?;
            *place = (base, bytes);
            reached_count = reached_count.saturating_add(1);
            own(base, bytes)?;
        }
    }
    let reached = reached.get(..reached_count).ok_or(Stopped::NoMemory)?;
    // Registers above the processor's address bits, or beyond the
    // device region, are registers of nothing (H5-13).
    if let Some((base, bytes)) = reached.iter().find(|(base, bytes)| {
        base.checked_add(*bytes)
            .is_none_or(|end| end > above.min(paging::MOST_DEVICES))
    }) {
        say!(
            "columen: STOP the firmware names registers at {base:#x}, {bytes:#x} bytes, and the processor has {width} address bits"
        );
        return Err(Stopped::Firmware(acpi::Error::NotMemory(*base)));
    }
    let owned = owned.get(..owned_count).ok_or(Stopped::NoMemory)?;
    for o in owned {
        // What was read as a table through the window was no
        // register of a device the tables themselves name.
        if window.touches(o.base.raw(), o.bytes) {
            say!(
                "columen: STOP a table of the firmware's lies in the registers at {:#x}",
                o.base.raw()
            );
            return Err(Stopped::Firmware(acpi::Error::NotMemory(o.base.raw())));
        }
        free.keep_out(o.base.raw(), o.bytes).map_err(stop_map)?;
    }
    // What the kernel proper is told nobody else has. Configuration
    // space is the root task's too, in pieces (H5-8), all but the
    // page of each IOMMU's own function: that page is the kernel's
    // alone, as the unit's registers are.
    let mut fenced = [Owned {
        base: Phys::new(0).ok_or(Stopped::NoMemory)?,
        bytes: 0,
    }; MOST_OWNED];
    let mut fenced_count = 0usize;
    for o in owned {
        let space = config.as_ref().and_then(|c| {
            c.ranges()
                .iter()
                .find(|c| c.function(c.first_bus, 0, 0) == Some(o.base.raw()))
        });
        let mut fence = |owned: Owned| -> Result<(), Stopped> {
            *fenced.get_mut(fenced_count).ok_or(Stopped::NoMemory)? = owned;
            fenced_count = fenced_count.saturating_add(1);
            Ok(())
        };
        let Some(space) = space else {
            fence(*o)?;
            continue;
        };
        for unit in iommus.as_ref().map_or(&[][..], |i| i.units()) {
            let [bus, low] = unit.function.to_be_bytes();
            let page = (unit.segment == space.segment)
                .then(|| space.function(bus, low >> 3, low & 7))
                .flatten()
                .and_then(Phys::new);
            if let Some(base) = page {
                fence(Owned { base, bytes: PAGE })?;
            }
        }
    }
    let fenced = fenced.get(..fenced_count).ok_or(Stopped::NoMemory)?;
    // The window's own pages were free too, and are taken.
    let free_bytes = free.bytes().saturating_add(
        window
            .tables()
            .map_or(0, |_| window::TABLES.saturating_mul(PAGE)),
    );
    say!(
        "columen: firmware: {cores} processors, {} iommus, {} config spaces, {} MiB free",
        iommus.map_or(0, |i| i.units().len()),
        config.map_or(0, |c| c.ranges().len()),
        free_bytes >> 20
    );

    // 6. The kernel's stacks and the processor's tables, in memory
    // taken before the kernel proper is given any: nothing it does
    // can write them. Until they are loaded a fault resets the
    // machine.
    let core_count_64 = u64::from(core_count);
    let own_tables = paging::own_tables(core_count_64).saturating_add(paging::device_tables(
        u64::try_from(reached.len()).map_err(|_| Stopped::NoMemory)?,
    ));
    let room = (|| {
        let mut take = |pages: u64| free.take(pages.checked_mul(PAGE)?, PAGE);
        Some(own::Room {
            tables: take(own_tables)?,
            stacks: take(core_count_64.checked_mul(paging::STACK_PAGES)?)?,
            segments: take(core_count_64)?,
            interrupts: take(1)?,
            stopping: take(1)?,
            first_state: take(1)?,
            spare: if p.spare() {
                Some(take(own::SPARE_PAGES)?)
            } else {
                None
            },
            shared: match p.state().0 {
                0 => 0,
                pages => take(pages)?,
            },
            locals: match p.state().1 {
                0 => 0,
                pages => take(pages.checked_mul(core_count_64)?)?,
            },
        })
    })();
    let Some(room) = room else {
        say!("columen: STOP not enough free memory for the kernel's stacks and tables");
        return Err(Stopped::NoMemory);
    };
    // Where another processor begins: one page below 1 MiB, which
    // is in no free memory and handed to nobody, and tables it can
    // name with 32 bits. Without either, this processor runs alone.
    let start_page = Free::low(h.regions(&firmware))
        .ok()
        .and_then(|mut low| low.take_below(1 << 20, 1));
    let start_tables = start_page.and_then(|_| free.take_below(1 << 32, paging::START_TABLES));
    // What is taken of the free memory is written down for the root
    // task, with the reason.
    let mut told_taken = [Taken {
        base: 0,
        bytes: 0,
        why: 0,
    }; MOST_TAKEN];
    let mut taken_count = 0usize;
    let mut note = |base: u64, pages: u64, why: Why| {
        if let Some(place) = told_taken.get_mut(taken_count) {
            *place = Taken {
                base,
                bytes: pages.saturating_mul(PAGE),
                why: why.raw(),
            };
        }
        taken_count = taken_count.saturating_add(1);
    };
    note(room.tables, own_tables, Why::Tables);
    note(
        room.stacks,
        core_count_64.saturating_mul(paging::STACK_PAGES),
        Why::Stacks,
    );
    note(room.segments, core_count_64, Why::Processor);
    note(room.interrupts, 1, Why::Processor);
    note(room.stopping, 1, Why::Processor);
    note(room.first_state, 1, Why::Processor);
    if let Some(spare) = room.spare {
        note(spare, own::SPARE_PAGES, Why::Test);
    }
    if let Some(tables) = window.tables() {
        note(tables, window::TABLES, Why::Tables);
    }
    if let Some(tables) = start_tables {
        note(tables, paging::START_TABLES, Why::Tables);
    }
    if room.shared != 0 {
        note(room.shared, p.state().0, Why::Cores);
    }
    if room.locals != 0 {
        note(
            room.locals,
            p.state().1.saturating_mul(core_count_64),
            Why::Cores,
        );
    }
    let Some(made) = own::make(
        p,
        &mapped,
        h.root_table,
        (core_count_64, u64::from(boot_core)),
        room,
        reached,
    ) else {
        say!("columen: STOP the kernel's stacks and tables could not be made");
        return Err(Stopped::Tables);
    };
    if own::first_state(p, &mapped, room.first_state, &state).is_none() {
        say!("columen: STOP the first state of the extended registers could not be written");
        return Err(Stopped::Tables);
    }
    // Looked at again, as the loader's were: every page just mapped
    // is the kernel's own, never run, and nothing else changed.
    // The whole half, not what was added alone: a builder that
    // wrote outside its own entries is found too.
    let again = paging::check_half_with(
        &Loaded(words.clone(), &mapped),
        h.root_table,
        |base, bytes| mapped.holds(base, bytes),
        |base, bytes| driven.holds(base, bytes),
    );
    if again.map(|half| (half.own, half.devices)).ok() != Some((made.pages, made.devices)) {
        say!("columen: STOP the kernel's own pages are not as they were made");
        return Err(Stopped::Tables);
    }
    if made.devices != 0 {
        say!(
            "columen: kernel's registers: {} iommus, {} config spaces, {} pin controllers, {} pages",
            driven.units().len(),
            driven.spaces().len(),
            driven.pins().len(),
            made.devices
        );
    }
    // The table of a starting processor: the kernel's half as it
    // is now, complete, and the one page.
    let start = match (start_page, start_tables) {
        (Some(page), Some(tables)) => {
            let Some(root) = own::start_table(p, &mapped, h.root_table, tables, page) else {
                say!("columen: STOP the table for starting processors could not be made");
                return Err(Stopped::Tables);
            };
            Some((page, root))
        }
        _ => None,
    };
    p.load_tables(made.segments, paging::INTERRUPT_TABLE);
    // Whether the fences the time counter is read between order.
    // Asked here and not with the processor's other features: the
    // register that makes them may be refused, and that is a fault
    // the kernel goes on from only with its own tables loaded.
    let fences = match crate::fenced(p) {
        Fence::Always => "between two fences, which order on this processor as on all of its maker's",
        Fence::Says => "between two fences, which the processor says always order",
        Fence::Set => "between two fences, which were set to order: the processor did not say they do",
        Fence::Other => "by the instruction that waits for what came before it: nothing says that this processor's fences order and they were not set to, and the kernel's other fences rest on nothing checked",
    };
    say!("columen: the time counter is read {fences}");
    let timing = match secret_timing(p) {
        Timing::NoSetting => "is as the processor has it: it names no setting for that",
        Timing::Set => "was set to tell nothing of the data",
        Timing::Refused => "may tell of the data: the processor did not take the setting",
    };
    say!("columen: the time that plain instructions take {timing}");
    // The one way in that is not an exception or interrupt, and the
    // two that are closed.
    let calls = p.calls();
    if let Err(refused) = syscall::apply(p, calls, made.segments) {
        say!("columen: STOP the registers of the ways in did not take their values: {refused:x?}");
        return Err(Stopped::Calls(refused));
    }
    say!(
        "columen: calls enter at {:#x}; 32-bit calls and SYSENTER are closed",
        calls.call
    );
    say!(
        "columen: stacks of {cores} cores mapped with gaps, {} pages; segment, task and interrupt tables loaded; the stop's page",
        made.pages
    );
    say!("columen: this is processor {boot_core} of the firmware's list, number {own_id:#x} at its interrupt controller");
    // The interrupt controller, in the mode whose registers are the
    // processor's own. Every local vector is masked and nothing is
    // asked of it yet, so no interrupt comes of this.
    if let Err(refused) = apic::on(p, own_id) {
        say!("columen: STOP the interrupt controller is not as set: {refused:x?}");
        return Err(Stopped::Controller(refused));
    }
    say!("columen: interrupt controller on, every local vector masked");
    // The core's timer: it interrupts when the time counter reaches
    // a count, and has no count yet.
    let once = if deadline {
        None
    } else {
        // It counts down at a rate no processor says: measured
        // against the time counter, three times, and believed only
        // where the three agree.
        let Some(hz) = time_hz else {
            say!("columen: STOP the timer counts down and the time counter's rate is not known: nothing to measure it by");
            return Err(Stopped::NoTimer);
        };
        let measured = match once_measured(p, hz) {
            Ok(measured) => measured,
            Err(refused) => {
                say!("columen: STOP the interrupt controller's timer is not as set: {refused:x?}");
                return Err(Stopped::Controller(refused));
            }
        };
        let Some(rate) = measured else {
            say!("columen: STOP the timer's rate does not measure the same three times");
            return Err(Stopped::NoTimer);
        };
        say!(
            "columen: the processor's timer cannot be set by a count of the time counter: it counts down, {} counts for 2^32 of the counter's",
            rate
        );
        Some(rate)
    };
    if let Err(refused) = timer_on(p, once.is_some()) {
        say!("columen: STOP the interrupt controller's timer is not as set: {refused:x?}");
        return Err(Stopped::Controller(refused));
    }
    if once.is_none() {
        say!(
            "columen: each core's timer interrupts at a count of the time counter; none is set yet"
        );
    } else {
        say!("columen: each core's timer interrupts when its count has run down; none is set yet");
    }
    match (start, cores) {
        (_, 1) => {}
        (Some((page, root)), _) => {
            say!("columen: other processors begin on the page at {page:#x}, with the table at {root:#x}");
        }
        (None, _) => {
            say!("columen: no other processor is started: no free page below 1 MiB, or no room below 4 GiB for a table");
        }
    }

    // 6a. No pin interrupts before an IOMMU judges it (C-H5-25):
    // every pin of every I/O interrupt controller and every line of
    // the two old ones is masked and read back before a unit is
    // touched. This processor takes no interrupt here: it has taken
    // none since the loader, and takes the first when it idles or
    // leaves for a program.
    if p.interrupts_on() {
        say!("columen: STOP the boot core takes interrupts before the iommus are on");
        return Err(Stopped::InterruptsOn);
    }
    let old = p.old_controllers();
    if old != [legacy::ALL; 2] {
        say!("columen: STOP the old interrupt controllers' masks read {old:x?}");
        return Err(Stopped::OldControllers(old));
    }
    let mut masked = 0u32;
    {
        let mut reach = devices::Reach::new(p.devices(), driven);
        for controller in driven.pins() {
            match ioapic::mask_all(&mut reach, *controller) {
                Ok(pins) => masked = masked.saturating_add(pins),
                Err(why) => {
                    say!("columen: STOP a pin is not known to be masked: {why:x?}");
                    return Err(Stopped::Pins(why));
                }
            }
        }
    }
    say!(
        "columen: {masked} pins of {} interrupt controllers masked and read back, and both old controllers",
        driven.pins().len()
    );

    // 6b. The IOMMUs, on this processor alone and before anything
    // is handed out: every device blocked, or no boot.
    let started = match iommus.as_ref().filter(|i| !i.units().is_empty()) {
        Some(found) => {
            let units = u64::try_from(found.units().len()).map_err(|_| Stopped::NoMemory)?;
            let bytes = units
                .saturating_mul(iommu::UNIT_MEMORY)
                .saturating_add(iommu::FUNCTION_MEMORY)
                .saturating_add(iommu::WATCH_MEMORY)
                .saturating_add(iommu::INTERRUPT_MEMORY)
                .saturating_add(iommu::NOTED_MEMORY);
            let Some(memory) = free.take(bytes, PAGE) else {
                say!("columen: STOP not enough free memory for the IOMMUs' tables");
                return Err(Stopped::NoMemory);
            };
            note(memory, bytes / PAGE, Why::Iommu);
            let mut reach = devices::Reach::new(p.devices(), driven);
            let mut through = words.clone();
            match iommu::start(
                &mut through,
                &mut reach,
                config.as_ref(),
                found,
                memory,
                own_id,
                // One in a millisecond; of a counter whose rate is not
                // known, one in as long as that takes the fastest.
                time_hz.map_or(1 << 23, |hz| hz / 1000),
            ) {
                Ok(started) => {
                    say!(
                        "columen: {units} iommus on, every device blocked; {} were on and went off first; answered at look {}",
                        started.were_on,
                        started.looks
                    );
                    say!(
                        "columen: {} functions behind them, none may start transfers, in {} groups",
                        started.functions,
                        started.groups
                    );
                    if started.silent != 0 {
                        say!(
                            "columen: {} iommus cannot say by an interrupt that they refused something",
                            started.silent
                        );
                    }
                    // Loud: on a machine whose firmware asks memory
                    // mapped as it is for every device, or whose
                    // groups' paths cannot be read again at `Attach`
                    // (H5-14), nothing can be driven.
                    if started.withheld != 0 {
                        say!(
                            "columen: {} functions are never given to a driver: memory mapped as is, or a path not read again; {} groups are given",
                            started.withheld,
                            started.places
                        );
                    }
                    if let Some((unit, head, tail)) = started.unread {
                        say!(
                            "columen: the firmware left events unread in the iommu at {unit:#x}: head {head:#x}, tail {tail:#x}"
                        );
                    }
                    if started.events != 0 {
                        say!(
                            "columen: the iommus logged {} events while they were started, none a fault of their own",
                            started.events
                        );
                    }
                    for unit in started.units() {
                        say!(
                            "columen: an iommu's registers are at {:#x}, its table at {:#x}",
                            unit.registers,
                            unit.table
                        );
                    }
                    // Only now, and only in a test image: every
                    // unit is on, was told to forget, and answered.
                    if let (Some(vector), Some(controller)) =
                        (p.opened_pins(), driven.pins().first())
                    {
                        for pin in 16..24 {
                            if let Err(why) = ioapic::open(&mut reach, *controller, pin, vector) {
                                say!("columen: STOP pin {pin} was not opened: {why:x?}");
                                return Err(Stopped::Pins(why));
                            }
                        }
                        say!(
                            "columen: TEST: pins 16 to 23 opened to vector {vector} after the iommus were on"
                        );
                    }
                    // Every unit has answered, and until here this
                    // processor took no interrupt: looked at again
                    // now, and it takes its first when it idles or
                    // leaves for a program, which is after the boot.
                    if p.interrupts_on() {
                        say!("columen: STOP the boot core takes interrupts before the iommus answered");
                        return Err(Stopped::InterruptsOn);
                    }
                    Some(started)
                }
                Err(why) => {
                    say!("columen: STOP the IOMMUs cannot be used: {why:x?}");
                    return Err(Stopped::Iommu(why));
                }
            }
        }
        None if p.without_iommu() => {
            say!("columen: NO IOMMU: a device that may start transfers writes where it likes");
            None
        }
        None => {
            say!("columen: STOP the firmware names no IOMMU");
            return Err(Stopped::NoIommu);
        }
    };

    // 6c. What the root task gets of the devices: only behind an
    // IOMMU, where a driver's device reaches nothing it was not
    // given. Each range is looked at against everything that is
    // memory or the kernel's own.
    let mut found = handed::Handed::none();
    if let (Some(_), Some(spaces), Some(units)) =
        (started.as_ref(), config.as_ref(), iommus.as_ref())
    {
        let apart = |base: u64, bytes: u64, other: u64, other_bytes: u64| {
            base.checked_add(bytes).is_some_and(|end| end <= other)
                || other
                    .checked_add(other_bytes)
                    .is_some_and(|end| end <= base)
        };
        let never = paging::WINDOW_NEVER;
        let allowed = |base: u64, bytes: u64| {
            base.checked_add(bytes).is_some_and(|end| end <= above)
                && apart(base, bytes, never.0, never.1.saturating_sub(never.0))
                && reached.iter().all(|(r, n)| apart(base, bytes, *r, *n))
                && h.regions(&firmware)
                    .all(|r| apart(base, bytes, r.base, r.bytes))
        };
        let mut reach = devices::Reach::new(p.devices(), driven);
        handed::find(&mut reach, spaces, units, allowed, &mut found);
        say!(
            "columen: for the root task: {} ranges of device memory, {} left out, {} registers passed over",
            found.ranges().len(),
            found.left_out,
            found.unread
        );
    }

    // 7. The kernel proper's memory, taken once.
    let reach = free.clone();
    let mut take = |bytes: u64| -> Result<Phys, Stopped> {
        free.take(bytes, PAGE)
            .and_then(Phys::new)
            .ok_or(Stopped::NoMemory)
    };
    // Vectors for devices' interrupts, where an IOMMU looks them up
    // and its narrow entry can name every processor: on a machine
    // with a processor numbered 255 or above at the interrupt
    // controllers, and on one whose devices are not held back, no
    // handler can be made.
    let narrow = processors
        .ids()
        .iter()
        .all(|id| amdvi::interrupt_entry(*id, 0).is_some());
    let vectors = match started {
        Some(_) if narrow => HANDLER_VECTORS,
        _ => 0,
    };
    if started.is_some() && !narrow {
        say!("columen: a processor's number is beyond what an interrupt table entry holds: no device's interrupt is delivered");
    }
    let core_memory = |base| CoreMemory {
        base,
        cores: core_count,
        record_full: RECORD_FULL,
        vectors,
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
    let rate = columen_abi::rate::Rate::of(time_hz.unwrap_or(0));
    let core_bytes = core_memory(Phys::new(0).ok_or(Stopped::NoMemory)?)
        .words()
        .saturating_mul(8);
    // A place for each group of devices: its Device object's header
    // and what the kernel keeps of the group beside it.
    let places = started.as_ref().map_or(0, |s| s.places);
    let group_bytes = u64::from(places).saturating_mul(2 * HEADER_BYTES);
    let taken = (|| {
        Ok((
            take(PAGE)?,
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
        taken.inspect_err(|_: &Stopped| {
            say!("columen: STOP not enough free memory for the kernel's objects");
        })?;
    let taken_bytes = free_bytes.saturating_sub(free.bytes());
    let pages = |bytes: u64| bytes.div_ceil(PAGE);
    note(template.raw(), 1, Why::Tables);
    note(root_body.raw(), pages(root_bytes), Why::Objects);
    note(headers.raw(), pages(header_room), Why::Objects);
    note(core_base.raw(), pages(core_bytes), Why::Cores);
    if let Some(base) = group_base {
        note(base.raw(), pages(group_bytes), Why::Iommu);
    }
    if let Some(page) = rate_page {
        note(page.raw(), 1, Why::Objects);
    }
    if taken_count > MOST_TAKEN {
        say!("columen: STOP the kernel took more ranges than it has room to say");
        return Err(Stopped::NoMemory);
    }

    // 8. What is left, in blocks, for the root task.
    let mut blocks = [Block { base: 0, bits: 0 }; MOST_BLOCKS];
    let (count, lost) = free.largest_blocks(MAX_UNTYPED_BITS, &mut blocks);
    let blocks = blocks.get(..count).ok_or(Stopped::NoMemory)?;
    let handed = blocks
        .iter()
        .fold(0u64, |n, b| n.saturating_add(bytes_of(b.bits)));
    if lost > handed / MOST_LOST {
        say!("columen: STOP {lost} bytes of free memory fit in no block");
        return Err(Stopped::Lost(lost));
    }
    let Some((first, rest)) = blocks.split_first() else {
        say!("columen: STOP no free memory");
        return Err(Stopped::NoMemory);
    };
    let header = |n: usize| {
        u64::try_from(n)
            .ok()
            .and_then(|n| n.checked_mul(HEADER_BYTES))
            .and_then(|o| headers.raw().checked_add(o))
            .and_then(Phys::new)
            .ok_or(Stopped::NoMemory)
    };
    let mut more = [MoreMemory {
        header: headers,
        base: headers,
        bits: 0,
    }; MOST_BLOCKS];
    for (n, (place, block)) in more.iter_mut().zip(rest).enumerate() {
        *place = MoreMemory {
            header: header(n.saturating_add(5))?,
            base: Phys::new(block.base).ok_or(Stopped::NoMemory)?,
            bits: block.bits,
        };
    }
    let more = more.get(..rest.len()).ok_or(Stopped::NoMemory)?;
    // The headers of the device ranges come after those of the blocks.
    let mut device_memory = [DeviceMemory {
        header: headers,
        base: headers,
        bits: 0,
    }; handed::MOST_RANGES];
    for (n, (place, range)) in device_memory.iter_mut().zip(found.ranges()).enumerate() {
        *place = DeviceMemory {
            header: header(n.saturating_add(MOST_BLOCKS).saturating_add(8))?,
            base: Phys::new(range.base).ok_or(Stopped::NoMemory)?,
            bits: range.bits,
        };
    }
    let device_memory = device_memory
        .get(..found.ranges().len())
        .ok_or(Stopped::NoMemory)?;

    // 9. The key.
    // The processor's entropy source itself where it has one, its
    // generator otherwise; each number checked against every one
    // before it. Four: two for the kernel's key and, drawn after
    // them, two for the root task's seed.
    let has = |leaf: u32, register: usize, bit: u32| {
        p.cpuid(0, 0).first().is_some_and(|most| *most >= leaf)
            && p.cpuid(leaf, 0)
                .get(register)
                .is_some_and(|r| r >> bit & 1 == 1)
    };
    let (has_seed, has_random) = (has(7, 1, 18), has(1, 2, 30));
    let mut from_seed = has_seed;
    let mut random = [0u64; 4];
    for n in 0..random.len() {
        let before = random.get(..n).unwrap_or(&[]);
        let seed = if has_seed {
            drawn(|| p.seed(), before)
        } else {
            None
        };
        let got = match seed {
            Some(r) => Some(r),
            None => {
                from_seed = false;
                if has_random {
                    drawn(|| p.random(), before)
                } else {
                    None
                }
            }
        };
        let Some(r) = got else {
            say!("columen: STOP the processor gives no random numbers");
            return Err(Stopped::NoRandom);
        };
        if let Some(word) = random.get_mut(n) {
            *word = r;
        }
    }
    let [key_0, key_1, task_0, task_1] = random;
    let keyed_at = p.time();
    let [s0, s1, s2, s3] = h.kernel_seed;
    let keys = Keys::new(
        key_0 ^ s0 ^ s2.rotate_left(32) ^ stir(entered ^ stir(mapped_at)),
        key_1 ^ s1 ^ s3.rotate_left(32) ^ stir(keyed_at ^ stir(entered.rotate_left(32))),
    );
    // The root task's seed: the other half of the firmware's bytes
    // and the two numbers drawn for it. Nothing that went into the
    // key goes into it, the times of the boot's steps included
    // (review finding C-H3-2).
    let [t0, t1, t2, t3] = h.task_seed;
    let seed = [
        t0 ^ task_0,
        t1 ^ task_1,
        t2 ^ stir(task_0.rotate_left(32)),
        t3 ^ stir(!task_1),
    ];
    say!(
        "columen: key from: the processor's {}, {}, the times of three steps",
        if from_seed {
            "entropy source (rdseed)"
        } else {
            "generator (rdrand)"
        },
        if h.seeded {
            "the firmware's random bytes"
        } else {
            "NO random bytes from the firmware"
        }
    );

    // 10. The kernel proper. Its memory reaches what was free at boot
    // and nothing else. The words of the kernel's half are copied to
    // a page of that memory first: the tables themselves stay out of
    // its reach.
    let mut mem = Ram::new(words.clone(), reach);
    for i in 0..256u64 {
        let from = h
            .root_table
            .checked_add(i.saturating_add(256).saturating_mul(8))
            .ok_or(Stopped::Tables)?;
        let to = template.word(i).ok_or(Stopped::Tables)?;
        columen_core::Mem::store(&mut mem, to, words.load(from)).map_err(Stopped::Kernel)?;
    }
    // Written once; every top table made later is copied from it.
    mem.seal(template.raw(), PAGE);
    // It is never brought up to date (review finding C-H-1), so what
    // every address space will have of the kernel is looked at in
    // the copy itself: the kernel's own pages and its device region
    // are there, all of them (review finding C-H5-2).
    let copied = paging::check_copied_half(
        &Loaded(words.clone(), &mapped),
        template.raw(),
        |base, bytes| mapped.holds(base, bytes),
        |base, bytes| driven.holds(base, bytes),
    );
    if copied.map(|half| (half.own, half.devices)).ok() != Some((made.pages, made.devices)) {
        say!("columen: STOP the kernel's half that every address space gets is not as it was made");
        return Err(Stopped::Tables);
    }
    let boot = Boot {
        root_header: header(0)?,
        root_body,
        root_slot_bits: ROOT_SLOT_BITS,
        untyped_header: header(1)?,
        untyped_base: Phys::new(first.base).ok_or(Stopped::NoMemory)?,
        untyped_bits: first.bits,
        more,
        controls: Some([header(2)?, header(3)?]),
        sched_control: Some(header(4)?),
        devices: device_memory,
        cores: Some(core_memory(core_base)),
        kernel_half: Some(template),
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
        // And the last of those.
        io_ports: Some(header(MOST_BLOCKS.saturating_add(7))?),
        groups: group_base.map(|base| Groups {
            base,
            count: places,
        }),
        owned: fenced,
    };
    let mut told = Told {
        memory: [Memory {
            base: 0,
            bits: 0,
            slot: 0,
        }; MOST_BLOCKS],
        memory_count: count,
        taken: told_taken,
        taken_count,
        processors: [Processor {
            apic: 0,
            boot: false,
            left: left::NOT_STARTED,
        }; acpi::MAX_PROCESSORS],
        processor_count: cores,
        time_hz: time_hz.unwrap_or(0),
        lost,
        task,
        // The ranges of device memory after the first take the slots
        // downwards from the one before the SchedControl's, and the
        // IrqControl the one below them, then the published page and
        // the I/O ports.
        free_slots: (
            boot.memory_index_of(u32::try_from(more.len()).map_err(|_| Stopped::NoMemory)?),
            boot.io_ports_index(),
        ),
        rate: boot.published.map(|_| boot.published_index()),
        io_ports: boot.io_ports_index(),
        controls: [
            boot.sched_control_index(),
            boot.iommu_control_index(),
            boot.exec_grant_index(),
            boot.irq_control_index(),
        ],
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
        function_count: found.functions().len(),
    };
    if told.free_slots.0 >= told.free_slots.1 {
        say!("columen: STOP the root task's first table has no room for the devices' ranges");
        return Err(Stopped::NoMemory);
    }
    for (to, from) in told.functions.iter_mut().zip(found.functions()) {
        *to = *from;
    }
    for (n, range) in (0u32..).zip(found.ranges()) {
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
    for (n, (to, from)) in told.processors.iter_mut().zip(processors.ids()).enumerate() {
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
    const _: () = assert!(BOOT_UNTYPED_INDEX == 2);
    // What a run past a budget costs its thread at most: no less than
    // what the kernel's own longest step can add to one here.
    // A timer that is set for later than a budget's end adds as much.
    let least = least_ahead(p, once.is_some(), time_hz.unwrap_or(0));
    say!("columen: a core's timer is set for {least} counts ahead at the least");
    let most_owed = match (time_hz, Phys::new(first.base)) {
        (Some(hz), Some(base)) if bytes_of(first.bits) >= columen_abi::ZERO_STEP => {
            let step = step_takes(p, &mut mem, base).map_err(Stopped::Kernel)?;
            let most = (MOST_OWED_MICROS.saturating_mul(hz) / 1_000_000)
                .max(MOST_OWED_STEPS.saturating_mul(step))
                .saturating_add(least);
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
            *to.next().ok_or(Stopped::NoMemory)? = at.raw();
        }
        from
    };
    let (mut kernel, root) = Kernel::boot(mem, keys, boot).map_err(|f| {
        say!("columen: STOP the kernel refused its boot: {f:?}");
        Stopped::Kernel(f)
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
            return Err(Stopped::NoMemory);
        }
    }
    // The core that boots starts here, before it does anything else
    // with the kernel, and every other core when it is started.
    kernel.start_core(u32::from(boot_core)).map_err(|f| {
        say!("columen: STOP the boot core could not start: {f:?}");
        Stopped::Kernel(f)
    })?;
    let facts = Facts {
        free: free_bytes,
        taken: taken_bytes,
        blocks: count,
        handed,
        lost,
        processors: cores,
        iommus: iommus.map_or(0, |i| i.units().len()),
        config_spaces: config.map_or(0, |c| c.ranges().len()),
        seeded: h.seeded,
        from_seed,
        stack: made.stacks.enter(),
        kept: made.stacks.kept(),
        stack_memory: room.stacks.saturating_add(
            u64::from(boot_core)
                .saturating_mul(paging::STACK_PAGES)
                .saturating_mul(PAGE),
        ),
        calls,
        page: made.segments,
        own: made.pages,
        extended: state,
        can: columen_hal::x86_64::common::of(|leaf, subleaf| p.cpuid(leaf, subleaf), state.mask),
        barrier,
        once,
        least,
        ports,
        first_state: room.first_state,
        spare: room.spare,
        time: time_hz.map(|hz| (hz, said.is_none())),
        core: u32::from(boot_core),
        shared: room.shared,
        locals: room.locals,
        started,
        start,
        segments: room.segments,
        stacks: room.stacks,
    };
    say!(
        "columen: kernel took {} KiB; {} blocks, {} MiB to the root task, {} KiB in none",
        taken_bytes >> 10,
        count,
        handed >> 20,
        lost >> 10
    );
    say!("columen: NOT YET: a timer, wide interrupt table entries");
    say!("columen: boot ok");
    Ok(Booted {
        kernel,
        root,
        seed,
        facts,
        told,
        #[cfg(feature = "checking")]
        sweeps_from,
    })
}
