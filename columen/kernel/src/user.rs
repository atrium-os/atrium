//! What the kernel's entries need to know of a program's registers,
//! which each architecture has its own of (the note on arm64, "The
//! calls and the first program").
//!
//! The calls (`call`) and the first program (`first`) are written once
//! over [`Registers`]: where the words of a trap are, how a thread is
//! made to begin, what the words of a fault mean. Nothing here is a
//! choice of the kernel's: the places are the ABI's
//! (`columen_abi::x86_64`, `columen_abi::aarch64`), the rules for what
//! a thread may have the hardware layer's.

use columen_abi::Access;
use columen_hal::elf;

/// The words of a trap, by what they are for. Each is a register on
/// every architecture.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Place {
    /// In: the trap's number. Out: the status.
    Trap,
    /// In: the capability the trap is made on.
    Capability,
    /// In and out: the message's header.
    Info,
    /// In: the second capability.
    Second,
    /// In: how long the trap waits.
    Timeout,
    /// In and out: a message word, by its number, below
    /// [`columen_abi::REGISTER_WORDS`].
    Word(usize),
}

/// How many message words are in registers.
pub const WORDS: usize = 6;
const _: () = assert!(columen_abi::REGISTER_WORDS == 6);

/// A fault in the ABI's words ([`columen_abi::fault`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Meant {
    /// What kind it is.
    pub kind: columen_abi::Fault,
    /// The address it was about, if it was about one, else zero.
    pub address: u64,
    /// The processor's word on it.
    pub error: u64,
    /// The processor's number for it.
    pub cause: u64,
}

/// A thread's registers on one architecture.
pub trait Registers: Copy + Default {
    /// As the words `Thread.ReadRegisters` and `Thread.WriteRegisters`
    /// carry, in the ABI's order.
    type Image: AsRef<[u64]> + AsMut<[u64]>;
    /// Why registers somebody gave are none a thread may have.
    type Refused: Copy + PartialEq + Eq + core::fmt::Debug;
    /// What of the processor decides which registers a thread may
    /// have. The machine knows it ([`crate::call::Enters::able`]).
    type Able: Copy;
    /// How long the instruction of a trap is. The processor saves the
    /// address after it.
    const CALL_LENGTH: u64;
    /// Whether a trap from outside the trap page can be sent on to an
    /// entry in it (kernel spec §5.2, trap dispatch): only where the
    /// program can still tell where it came from.
    const DISPATCHES: bool;
    /// What the image of the first program is for.
    const MACHINE: elf::Machine;

    /// The register that has this word.
    fn get(&self, place: Place) -> u64;
    /// Set it.
    fn set(&mut self, place: Place, value: u64);
    /// Where the thread runs next.
    fn instruction(&self) -> u64;
    /// Have it run there next.
    fn go_to(&mut self, address: u64);
    /// An image with nothing in it.
    fn blank() -> Self::Image;
    /// The image of these registers.
    fn image(&self) -> Self::Image;
    /// The registers of an image.
    fn from_image(image: &Self::Image) -> Self;
    /// What of these a thread may have (the hardware layer's `clean`).
    ///
    /// # Errors
    /// The first value no thread may have.
    fn clean(&self, able: Self::Able) -> Result<Self, Self::Refused>;
    /// The registers of a thread at `instruction` with its stack
    /// pointer at `stack`, and everything else as a new thread has it.
    fn first(instruction: u64, stack: u64) -> Self;
    /// The registers a program begins with: at `entry`, as a function
    /// that was called with one argument finds them, with its stack
    /// ending at `stack`, which is a multiple of 16.
    fn begin(entry: u64, stack: u64, argument: u64) -> Self;
    /// A word of the page of trap stubs.
    fn trap_page_word(word: u64) -> u64;
    /// What a fault of a program means, from the three words the
    /// processor's entry gave ([`crate::call::Why::Processor`]).
    fn meant(vector: u64, error: u64, address: u64) -> Meant;
    /// What the program was after, if this fault may be one that the
    /// tables already answer (review finding A64-9): only where the
    /// architecture allows a processor to go by an entry that is no
    /// longer there without being told.
    fn may_be_stale(vector: u64, error: u64) -> Option<Access> {
        let _ = (vector, error);
        None
    }
}
