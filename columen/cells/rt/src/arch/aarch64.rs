//! arm64 (`columen_abi::aarch64`, kernel spec §5.2).
//!
//! What differs from x86-64's is the trap, the counter, the stops, the
//! vector register of `hold`, `touch` and the entry's calling
//! convention; the rest is the same code (to be shared with x86-64's
//! once the cells thread agrees where). `message` says none: what a
//! device writes to send an interrupt on arm64 is the board's (an MSI
//! frame, behind the SMMU), and that is not decided yet.

use crate::buffer::{self, Buffer};
use crate::clock::{self, Clock};
use crate::record::{self, Record};
use crate::{Gate, Registers};
use columen_abi::aarch64::TRAP_PAGE_CALL;
use columen_abi::boot::{Info, HEADER_WORDS};
use core::arch::asm;
use core::sync::atomic::AtomicU64;

// The page begins with the call: its address is the call's.
const _: () = assert!(TRAP_PAGE_CALL == 0);

/// A cell's page of trap stubs: the only place its traps are made
/// from. It begins with `SVC #0` and `RET`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TrapPage {
    address: u64,
}

impl TrapPage {
    /// The trap page mapped at `address`.
    ///
    /// # Safety
    /// `address` is where the kernel, or whoever built this cell,
    /// mapped the cell's registered trap page to be run, and it stays
    /// mapped while the value is used. The page holds `SVC #0`
    /// followed by `RET` at its first byte.
    #[must_use]
    pub const unsafe fn at(address: u64) -> TrapPage {
        TrapPage { address }
    }
}

impl Gate for TrapPage {
    fn enter(&self, r: &mut Registers) {
        let [a, b, c, d, e, f] = &mut r.words;
        // SAFETY: by `TrapPage::at` the address holds `SVC #0` and
        // `RET`, so control comes back here by the link register, which
        // is given up, with the stack as it was. Every register the
        // kernel may write (`x0` to `x10`, `columen_abi::aarch64`'s
        // `KEPT_FROM`) is named. The block takes no option: the kernel
        // may write the thread's message buffer and its rate page during
        // the trap, so memory is not promised unchanged (`nomem`,
        // `readonly`); nothing is pushed (but the kernel's own frame is
        // not the program's stack, so `nostack` is not claimed either,
        // as on x86-64); and the flags are the kernel's to leave, which
        // it does, but are not promised (`preserves_flags`).
        unsafe {
            asm!(
                "blr {page}",
                page = in(reg) self.address,
                inout("x7") r.trap,
                inout("x0") r.capability,
                inout("x1") r.info,
                inout("x2") r.second,
                inout("x3") r.timeout,
                inout("x4") *a, inout("x5") *b, inout("x6") *c,
                inout("x8") *d, inout("x9") *e, inout("x10") *f,
                out("x30") _,
            );
        }
    }
}

/// What this program wrote before is there for others, devices too, before
/// what it writes after; and nothing after is read before what was read
/// before. Between a buffer that a device reads and the word that tells
/// it to, and between the word by which it says that it is done and what
/// it wrote. `DSB SY`: a device is no core of the inner shareable domain,
/// which `DMB ISH` (a fence's) is for.
pub fn order() {
    // SAFETY: a barrier; nothing in memory changes. Not `nomem`, so
    // that the accesses on either side stay there.
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
}

/// The processor's count of time (`CNTVCT_EL0`), read in its place
/// among the instructions around it (`ISB` before and after, as the
/// kernel reads it): a reading set beside a deadline says the moment
/// the code says.
#[must_use]
pub fn counter() -> u64 {
    let count: u64;
    // SAFETY: a read of the virtual counter, which the kernel lets
    // programs read, and `ISB` change nothing.
    unsafe {
        asm!("isb", "mrs {}, cntvct_el0", "isb", out(reg) count, options(nomem, nostack, preserves_flags));
    }
    count
}

/// What a device writes, and where, to send the message that is entry
/// `n` of its group's table: none on arm64 until the board's MSI frames
/// are decided, so the device manager refuses a driver's interrupts
/// before it writes anything to the device (the cells thread's choice).
#[must_use]
pub const fn message(_: u8) -> Option<(u64, u32)> {
    None
}

/// The cell cannot go on: an instruction that is none, which is the
/// thread's fault for whoever handles its faults.
pub fn stop() -> ! {
    loop {
        // SAFETY: UDF is defined to raise an undefined-instruction
        // exception and do nothing else.
        unsafe { asm!("udf #0", options(nomem, nostack)) };
    }
}

/// As [`stop`], with two words of why in the first two registers of a
/// function's arguments (`x0`, `x1`): when nobody hears of the fault,
/// the kernel writes them down as the machine stops.
pub fn stop_saying(step: u64, why: u64) -> ! {
    loop {
        // SAFETY: as in `stop`; the registers are only loaded.
        unsafe { asm!("udf #0", in("x0") step, in("x1") why, options(nomem, nostack)) };
    }
}

/// Put `word` into a vector register, for a test of who keeps those:
/// a program for this target (`softfloat`) is built without them, so
/// that nothing but the kernel's switches changes it before [`held`]
/// reads it.
pub fn hold(word: u64) {
    // SAFETY: `FMOV D7, X0`, as its word because the target has no
    // vector registers: it changes that one register, which nothing
    // the compiler writes uses, and the kernel gives programs NEON and
    // keeps each thread's (`columen_abi::aarch64::NEON`).
    unsafe {
        asm!(".inst 0x9e670007", in("x0") word, options(nomem, nostack, preserves_flags));
    }
}

/// What the vector register [`hold`] names has in it. Only on a target
/// built without vector registers is that what was put there.
#[must_use]
pub fn held() -> u64 {
    let word: u64;
    // SAFETY: `FMOV X0, D7`, as its word as above: it changes `x0` alone.
    unsafe {
        asm!(".inst 0x9e6600e0", out("x0") word, options(nomem, nostack, preserves_flags));
    }
    word
}

/// Read the word at `address`, wherever that is: for a test's thread
/// that is to fault there.
///
/// # Safety
/// The word is mapped to be read and `address` is a multiple of 8, or
/// nothing is mapped there and the thread is to end by it.
#[must_use]
pub unsafe fn touch(address: u64) -> u64 {
    let word: u64;
    // SAFETY: by the contract. An access the compiler sees nothing
    // of, so an address with nothing at it is the processor's matter.
    unsafe {
        asm!("ldr {word}, [{at}]", at = in(reg) address, word = out(reg) word,
            options(readonly, nostack, preserves_flags));
    }
    word
}

/// Whether the `count` words from `address` on are all nought; then
/// each of them is `word`. For a test of memory that has just come.
///
/// # Safety
/// They are mapped to be read and written, `address` is a multiple of
/// 8, and nothing else in the program uses them.
#[must_use]
pub unsafe fn nought_then(address: u64, count: usize, word: u64) -> bool {
    let Ok(address) = usize::try_from(address) else {
        return false;
    };
    let first = core::ptr::with_exposed_provenance_mut::<u64>(address);
    let mut nought = 0;
    for n in 0..count {
        let at = first.wrapping_add(n);
        // SAFETY: by the contract, one of the words. What was there
        // comes from outside the program.
        nought |= unsafe { at.read_volatile() };
        // SAFETY: as above.
        unsafe { at.write_volatile(word) };
    }
    nought == 0
}

/// The message buffer mapped at `address`.
///
/// # Safety
/// `address` is a multiple of 8 at which one frame of 4 KiB is mapped
/// to be read and written **for the rest of the program**, and that
/// frame is the buffer of the thread that uses the value and of no
/// other thread. A cell that moves or unmaps its buffer must not have
/// made this value for it: the lifetime is the program's.
#[must_use]
pub unsafe fn buffer_at(address: usize) -> Buffer<'static> {
    // SAFETY: by the function's contract 512 words are mapped there,
    // aligned, for good; they are shared with the kernel, which
    // writes them at any moment, and atomic words are what such
    // memory may be read and written as.
    Buffer::over(unsafe {
        &*core::ptr::with_exposed_provenance::<[AtomicU64; buffer::WORDS]>(address)
    })
}

/// The rate page mapped at `address`.
///
/// # Safety
/// `address` is a multiple of 8 at which the kernel's rate page is
/// mapped to be read for the rest of the program.
#[must_use]
pub unsafe fn clock_at(address: usize) -> Clock<'static> {
    // SAFETY: by the function's contract the page's first words are
    // mapped there, aligned, for good; the kernel may write them at
    // any moment, and they are only ever loaded here.
    Clock::over(unsafe {
        &*core::ptr::with_exposed_provenance::<[AtomicU64; clock::WORDS]>(address)
    })
}

/// Words that nobody writes, mapped at `address`: the boot
/// information, or a cell's start record.
///
/// # Safety
/// `address` is a multiple of 8 at which `count` words are mapped to
/// be read for the rest of the program, in frames that are sealed or
/// that nothing has mapped for writing: a start record's frame is
/// one its loader has already unmapped from itself.
#[must_use]
pub unsafe fn words_at(address: usize, count: usize) -> &'static [u64] {
    // SAFETY: by the function's contract.
    unsafe {
        core::slice::from_raw_parts(core::ptr::with_exposed_provenance::<u64>(address), count)
    }
}

/// Put `bytes` at `address`.
///
/// # Safety
/// `address` is not nought, at least as many bytes are mapped there
/// to be read and written, and no reference to any of them is alive.
pub(crate) unsafe fn fill_at(address: usize, bytes: &[u8]) {
    // SAFETY: by the contract; a byte has no alignment.
    let there = unsafe {
        core::slice::from_raw_parts_mut(
            core::ptr::with_exposed_provenance_mut::<u8>(address),
            bytes.len(),
        )
    };
    there.copy_from_slice(bytes);
}

/// Fill `into` with the bytes from `address` on.
///
/// # Safety
/// `address` is not nought, at least as many bytes are mapped there
/// to be read, and nobody writes to them meanwhile.
pub(crate) unsafe fn read_at(address: usize, into: &mut [u8]) {
    // SAFETY: by the contract; a byte has no alignment.
    let there = unsafe {
        core::slice::from_raw_parts(
            core::ptr::with_exposed_provenance::<u8>(address),
            into.len(),
        )
    };
    into.copy_from_slice(there);
}

/// The four bytes at `address`, read once and as they are now.
///
/// # Safety
/// `address` is a multiple of four and not nought, and four bytes are
/// mapped there to be read.
pub(crate) unsafe fn read_register(address: usize) -> u32 {
    // SAFETY: by the contract. No reference is made, so whoever else
    // writes there changes nothing that is taken to stay.
    unsafe { core::ptr::with_exposed_provenance::<u32>(address).read_volatile() }
}

/// The two bytes at `address`, read once and as they are now.
///
/// # Safety
/// As [`read_register`], with two bytes.
pub(crate) unsafe fn read_short_register(address: usize) -> u16 {
    // SAFETY: by the contract, as in `read_register`.
    unsafe { core::ptr::with_exposed_provenance::<u16>(address).read_volatile() }
}

/// The byte at `address`, read once and as it is now.
///
/// # Safety
/// As [`read_register`], with one byte.
pub(crate) unsafe fn read_byte_register(address: usize) -> u8 {
    // SAFETY: by the contract, as in `read_register`.
    unsafe { core::ptr::with_exposed_provenance::<u8>(address).read_volatile() }
}

/// Write the byte at `address`, once and now.
///
/// # Safety
/// As [`write_register`], with one byte.
pub(crate) unsafe fn write_byte_register(address: usize, byte: u8) {
    // SAFETY: by the contract.
    unsafe { core::ptr::with_exposed_provenance_mut::<u8>(address).write_volatile(byte) }
}

/// Write the four bytes at `address`, once and now.
///
/// # Safety
/// `address` is a multiple of four and not nought, and four bytes are
/// mapped there to be written, of which no reference is made anywhere.
pub(crate) unsafe fn write_register(address: usize, word: u32) {
    // SAFETY: by the contract.
    unsafe { core::ptr::with_exposed_provenance_mut::<u32>(address).write_volatile(word) }
}

/// Write the two bytes at `address`, once and now.
///
/// # Safety
/// As [`write_register`], with two bytes.
pub(crate) unsafe fn write_short_register(address: usize, word: u16) {
    // SAFETY: by the contract.
    unsafe { core::ptr::with_exposed_provenance_mut::<u16>(address).write_volatile(word) }
}

/// The start record at `at`, or nothing if it is none of this
/// version.
///
/// # Safety
/// `at` is the address whoever built this cell handed its first
/// thread: one page it mapped there, sealed, for the rest of the
/// program.
#[must_use]
pub(crate) unsafe fn record(at: u64) -> Option<Record<'static>> {
    let at = usize::try_from(at).ok()?;
    // SAFETY: by the contract, and a page is longer than any record.
    Record::read(unsafe { words_at(at, record::MOST_WORDS) })
}

/// The boot information at `at`, or nothing if it is none of this
/// version.
///
/// # Safety
/// `at` is the address the kernel handed the program's entry: boot
/// information it mapped there, sealed, for the rest of the program.
#[must_use]
pub(crate) unsafe fn information(at: u64) -> Option<Info<'static>> {
    let at = usize::try_from(at).ok()?;
    // SAFETY: the information is at least its header.
    let head = unsafe { words_at(at, usize::from(HEADER_WORDS)) };
    let count = Info::length(head)?;
    // SAFETY: the header says how many words there are, and the
    // kernel mapped them all.
    let all = unsafe { words_at(at, count) };
    Info::read(all).ok()
}

/// Random words, overwritten when they are let go.
pub struct Seed([u64; SEED_WORDS]);

/// How many random words the kernel gives the root task.
pub const SEED_WORDS: usize = 4;

impl Seed {
    /// Of words that are somebody's already: for a test.
    #[must_use]
    pub const fn of(words: [u64; SEED_WORDS]) -> Seed {
        Seed(words)
    }

    /// The words.
    #[must_use]
    pub const fn words(&self) -> &[u64; SEED_WORDS] {
        &self.0
    }
}

impl Drop for Seed {
    fn drop(&mut self) {
        // SAFETY: a store to the value's own words. It is volatile so
        // that it is made although nothing reads them again.
        unsafe { core::ptr::write_volatile(&raw mut self.0, [0; SEED_WORDS]) };
    }
}

/// Take the random words out of the page at `at` and overwrite the
/// page.
///
/// # Safety
/// `at` is a multiple of 8 at which one page is mapped to be read and
/// written, and nothing else uses it.
#[must_use]
pub(crate) unsafe fn take_seed(at: usize) -> Seed {
    // SAFETY: by the contract, a page of aligned words that nothing
    // else uses.
    let page = unsafe { &mut *core::ptr::with_exposed_provenance_mut::<[u64; 512]>(at) };
    let mut seed = Seed([0; SEED_WORDS]);
    for (to, from) in seed.0.iter_mut().zip(page.iter()) {
        *to = *from;
    }
    for word in page {
        // SAFETY: a store to a word that is borrowed here. Volatile,
        // so that it is made although the page is not read again.
        unsafe { core::ptr::write_volatile(word, 0) };
    }
    seed
}

/// The ABI of this processor's registers: what `start` and `log` are to
/// take a thread's image and a trap's registers from, in place of
/// naming x86-64's (a change outside this directory, the cells
/// thread's).
pub use columen_abi::aarch64 as abi;

/// How many words a thread's registers are (`Thread.WriteRegisters`).
pub const IMAGE: usize = 35;

/// The word of a thread's registers that is where it runs next.
pub const INSTRUCTION: usize = abi::INSTRUCTION_WORD;
const _: () = assert!(abi::REGISTER_IMAGE == 35);

/// The registers a thread begins with at `entry`, of [`Entry`]'s form,
/// called with `with` on a stack that ends at `stack_end`: `x0` and
/// `x1` the two words, the stack pointer the end (a multiple of 16, as
/// AAPCS64 has it at every call; nothing is pushed), the link register
/// nought, so that a return goes nowhere, the processor state EL0's
/// with nothing masked. Nothing for a stack that does not end at a
/// multiple of 16.
#[must_use]
pub fn begin(entry: u64, stack_end: u64, with: [u64; 2]) -> Option<[u64; IMAGE]> {
    if stack_end & 15 != 0 {
        return None;
    }
    let mut image = [0u64; IMAGE];
    let [first, second] = with;
    for (word, value) in [
        (usize::from(abi::Register::X0.raw()), first),
        (usize::from(abi::Register::X1.raw()), second),
        (abi::STACK_WORD, stack_end),
        (abi::INSTRUCTION_WORD, entry),
    ] {
        *image.get_mut(word)? = value;
    }
    Some(image)
}

/// What a thread of a program begins in: a function that is given two
/// words (`x0`, `x1`) and does not return.
pub type Entry = extern "C" fn(u64, u64) -> !;

/// The address of a thread's first instruction.
#[must_use]
#[allow(clippy::as_conversions)]
pub fn address_of(entry: Entry) -> u64 {
    // A function's address is no conversion any trait makes. No
    // `unsafe`: it is a number until a thread's registers get it.
    u64::try_from((entry as *const ()).addr()).unwrap_or(0)
}
