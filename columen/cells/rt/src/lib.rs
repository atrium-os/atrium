//! The runtime of a Columen cell (design: `docs/spec/columen-cells.md`).
//!
//! This crate is the one place above the kernel that knows trap
//! numbers, which register carries what, and where a method's
//! arguments lie. It takes every one of them from `columen-abi`, so
//! when the ABI moves this crate changes and no cell does.
//!
//! Everything goes into the kernel through one door, a [`Gate`]: the
//! registers of a trap in, the registers of its answer out. On a
//! machine the gate is the cell's trap page ([`arch`]); on a host it is
//! a test's stand-in. All other code here is safe and is generic over
//! the gate, so it runs under `cargo test` anywhere.
//!
//! What a type here says about a capability ([`cap::Cap`]) is the
//! holder's bookkeeping and no boundary: the kernel judges every call
//! by what is in the slot, and its answer is passed on as it came.
#![no_std]

pub mod arch;
pub mod badge;
pub mod buffer;
pub mod cap;
pub mod clock;
pub mod ipc;
#[cfg(feature = "test-kernel")]
pub mod log;
pub mod memory;
pub mod record;
pub mod rows;
pub mod secret;
pub mod sheets;
pub mod slots;
pub mod start;
pub mod window;

/// Whether this build can say lines through a test image's kernel
/// (module `log`). A program holds it against its own feature when it is
/// built, so that no other crate of a build turns it on unseen.
pub const TEST_KERNEL: bool = cfg!(feature = "test-kernel");

use columen_abi::Trap;

/// The registers of a trap, as this processor's ABI assigns them
/// (`arch::own::abi`): in,
/// what the trap is made with; out, in the same fields, what the
/// kernel answered. Every trap passes all of them, so none goes into
/// the kernel "as it happens to be" (a blocking trap reads the
/// deadline whatever is there).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Registers {
    /// In: the trap number. Out: the status word.
    pub trap: u64,
    /// In: the slot address of the capability. Out: the badge.
    pub capability: u64,
    /// In and out: the message header.
    pub info: u64,
    /// In: the second capability of the traps that take two.
    pub second: u64,
    /// In: the deadline of a trap that blocks.
    pub timeout: u64,
    /// In and out: the message words that registers carry.
    pub words: [u64; 6],
}

impl Registers {
    /// The registers of `trap` with everything else nought. A deadline
    /// of nought only asks ([`columen_abi::NO_WAIT`]): a trap that may
    /// wait is given its deadline by whoever makes it.
    #[must_use]
    pub const fn of(trap: Trap) -> Registers {
        Registers {
            trap: trap.raw(),
            capability: 0,
            info: 0,
            second: 0,
            timeout: columen_abi::NO_WAIT,
            words: [0; 6],
        }
    }
}

const _: () = assert!(columen_abi::REGISTER_WORDS == 6);

/// The way into the kernel.
pub trait Gate {
    /// Make the trap `r` describes and leave the kernel's answer in
    /// `r`. The kernel may have written the thread's message buffer
    /// and its other shared pages before this returns.
    fn enter(&self, r: &mut Registers);
}

impl<G: Gate + ?Sized> Gate for &G {
    fn enter(&self, r: &mut Registers) {
        (**self).enter(r);
    }
}

/// Why something was not done.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// The kernel refused, with this.
    Kernel(columen_abi::Error),
    /// The kernel answered with a status word that is no status. The
    /// word is kept: it is never read as success or as another error.
    Unknown(u64),
    /// The runtime would have written a call that the ABI's table of
    /// arguments does not describe: the table and this crate differ.
    /// Nothing was sent.
    Layout(columen_abi::Method),
    /// The message has more words, or more capabilities, than a
    /// message can have. Nothing was sent.
    TooLong,
    /// The message needs the thread's message buffer and none was
    /// given. Nothing was sent.
    NoBuffer,
    /// A call that was to be made again ([`again`]) was made as often
    /// as its bound allows and the kernel still said to make it again,
    /// with this.
    Spent(columen_abi::Error),
    /// No free slot to put a capability in. Nothing was sent.
    NoSlot,
    /// The kernel's answer has a header no kernel writes.
    BadAnswer(u64),
}

impl Error {
    /// The kernel's own error, if this is one.
    #[must_use]
    pub const fn kernel(self) -> Option<columen_abi::Error> {
        match self {
            Error::Kernel(e) => Some(e),
            _ => None,
        }
    }

    /// The error as a word, for a place that takes no more: the
    /// kernel's as they are, below 2^32, and above them which of the
    /// runtime's it is, with the low half of what it carries.
    #[must_use]
    pub fn word(self) -> u64 {
        let (which, with) = match self {
            Error::Kernel(e) => (0u64, u64::from(e.raw())),
            Error::Unknown(n) => (1, n),
            Error::Layout(method) => (2, u64::from(method.raw())),
            Error::TooLong => (3, 0),
            Error::NoBuffer => (4, 0),
            Error::Spent(e) => (5, u64::from(e.raw())),
            Error::NoSlot => (6, 0),
            Error::BadAnswer(n) => (7, n),
        };
        which << 32 | with & 0xffff_ffff
    }
}

/// What a status word says: nothing for success, else why not.
///
/// # Errors
/// The kernel's error, or [`Error::Unknown`] for a word that is none.
pub const fn judged(status: u64) -> Result<(), Error> {
    match columen_abi::status(status) {
        Some(Ok(())) => Ok(()),
        Some(Err(e)) => Err(Error::Kernel(e)),
        None => Err(Error::Unknown(status)),
    }
}

/// Make a call that the kernel may ask to have made again
/// (`Busy`, `Preempted`), at most `limit` times, with `between` run
/// before each further try (a `Yield`, for `Busy`, which says another
/// core has yet to do something).
///
/// # Errors
/// The call's own error; [`Error::Spent`] if the last of `limit` tries
/// was still told to try again. Never loops beyond `limit`.
pub fn again<T>(
    limit: u32,
    mut call: impl FnMut() -> Result<T, Error>,
    mut between: impl FnMut(),
) -> Result<T, Error> {
    let mut last = columen_abi::Error::Busy;
    for attempt in 0..limit {
        if attempt != 0 {
            between();
        }
        match call() {
            Err(Error::Kernel(e)) if e.retryable() => last = e,
            other => return other,
        }
    }
    Err(Error::Spent(last))
}

/// How many times an `Untyped.Retype` that makes `bytes` of objects
/// can answer `Preempted` for zeroing, and so how often it is worth
/// making again: once for every step of zeroing
/// ([`columen_abi::ZERO_STEP`]) the untyped object of `2^untyped_bits`
/// bytes can need, and a few more for its other reasons.
#[must_use]
pub fn retype_tries(untyped_bits: u8) -> u32 {
    let bytes = 1u64
        .checked_shl(u32::from(untyped_bits))
        .unwrap_or(u64::MAX);
    let steps = bytes.div_ceil(columen_abi::ZERO_STEP);
    u32::try_from(steps)
        .unwrap_or(u32::MAX)
        .saturating_add(RETYPE_MARGIN)
}

/// Tries of a `Retype` beyond those its zeroing explains.
pub const RETYPE_MARGIN: u32 = 8;
