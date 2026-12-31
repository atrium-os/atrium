//! What is particular to arm64: how a program makes a trap and has it
//! answered, the words of a thread's registers, what a fault's words
//! mean, and what processors can do beyond the least.

/// The page every address space has for making calls, as bytes: `SVC
/// #0` and `RET`. Only here may an `SVC` be (kernel spec §5.2); the
/// rest is breakpoints. A program calls the address of its trap page
/// plus [`TRAP_PAGE_CALL`] (`BLR`, which takes `x30`).
pub const TRAP_PAGE_CODE: [u8; 8] = [0x01, 0x00, 0x00, 0xd4, 0xc0, 0x03, 0x5f, 0xd6];
/// What the rest of the page is filled with: `BRK #0`.
pub const TRAP_PAGE_FILL: [u8; 4] = [0x00, 0x00, 0x20, 0xd4];
/// Where in the page the one `SVC` is.
pub const TRAP_PAGE_CALL: u64 = 0;

numbered! {
    /// What processors can do beyond what every ARMv8.0 processor with
    /// NEON can, by the bit in [`crate::processors::Processors::can`].
    /// New ones are added at the end.
    pub enum Can: u32 {
        /// `FEAT_AES`: `AESE` and its kin.
        Aes = 0, "AES";
        /// `FEAT_PMULL`: polynomial multiplication of 64-bit words.
        CarrylessMultiply = 1, "PMULL";
        /// `FEAT_SHA1`, the architecture's name for it.
        Sha1 = 2, "SHA1";
        /// `FEAT_SHA256`, the architecture's name for it.
        Sha256 = 3, "SHA256";
        /// `FEAT_SHA512`, the architecture's name for it.
        Sha512 = 4, "SHA512";
        /// `FEAT_SHA3`, the architecture's name for it.
        Sha3 = 5, "SHA3";
        /// `FEAT_CRC32`, the architecture's name for it.
        Crc32 = 6, "CRC32";
        /// `FEAT_LSE`: atomic instructions in one step.
        Atomics = 7, "LSE";
        /// `FEAT_LSE2`: loads and stores of 16 bytes in one step.
        PairsWhole = 8, "LSE2";
        /// `FEAT_RDM`, the architecture's name for it.
        RoundingMultiply = 9, "RDM";
        /// `FEAT_DotProd`, the architecture's name for it.
        DotProduct = 10, "DotProd";
        /// `FEAT_FHM`, the architecture's name for it.
        HalfFloatWiden = 11, "FHM";
        /// `FEAT_FP16`, the architecture's name for it.
        HalfFloats = 12, "FP16";
        /// `FEAT_JSCVT`, the architecture's name for it.
        ScriptConvert = 13, "JSCVT";
        /// `FEAT_FCMA`, the architecture's name for it.
        ComplexNumbers = 14, "FCMA";
        /// `FEAT_LRCPC`, the architecture's name for it.
        AcquireWeaker = 15, "LRCPC";
        /// `FEAT_LRCPC2`, the architecture's name for it.
        AcquireWeaker2 = 16, "LRCPC2";
        /// `FEAT_FlagM`, the architecture's name for it.
        Flags = 17, "FlagM";
        /// `FEAT_FlagM2`, the architecture's name for it.
        Flags2 = 18, "FlagM2";
        /// `FEAT_FRINTTS`, the architecture's name for it.
        RoundToInteger = 19, "FRINTTS";
        /// `FEAT_BF16`, the architecture's name for it.
        BrainFloats = 20, "BF16";
        /// `FEAT_I8MM`, the architecture's name for it.
        ByteMatrices = 21, "I8MM";
        /// `FEAT_DIT`: the time of an instruction does not depend on its data, while the program has it on.
        EvenTime = 22, "DIT";
        /// `FEAT_SB`, the architecture's name for it.
        SpeculationBarrier = 23, "SB";
    }
}

impl Can {
    /// The bit.
    #[must_use]
    pub const fn bit(self) -> u64 {
        // The numbers are below 64: `every_bit_fits` in the tests.
        1u64.wrapping_shl(self.raw())
    }
}

/// The bit of [`crate::processors::Processors::registers`] for the 32
/// registers of NEON with `FPCR` and `FPSR`. The kernel keeps them for
/// every thread, so it is always set.
pub const NEON: u64 = 1;
/// What a program needs to save those itself: 32 of 16 bytes, and the
/// two control registers in 16 more.
pub const NEON_SAVED: u64 = 528;

numbered! {
    /// The general registers.
    pub enum Register: u8 {
        /// `x0`
        X0 = 0, "x0";
        /// `x1`
        X1 = 1, "x1";
        /// `x2`
        X2 = 2, "x2";
        /// `x3`
        X3 = 3, "x3";
        /// `x4`
        X4 = 4, "x4";
        /// `x5`
        X5 = 5, "x5";
        /// `x6`
        X6 = 6, "x6";
        /// `x7`
        X7 = 7, "x7";
        /// `x8`
        X8 = 8, "x8";
        /// `x9`
        X9 = 9, "x9";
        /// `x10`
        X10 = 10, "x10";
        /// `x11`
        X11 = 11, "x11";
        /// `x12`
        X12 = 12, "x12";
        /// `x13`
        X13 = 13, "x13";
        /// `x14`
        X14 = 14, "x14";
        /// `x15`
        X15 = 15, "x15";
        /// `x16`
        X16 = 16, "x16";
        /// `x17`
        X17 = 17, "x17";
        /// `x18`
        X18 = 18, "x18";
        /// `x19`
        X19 = 19, "x19";
        /// `x20`
        X20 = 20, "x20";
        /// `x21`
        X21 = 21, "x21";
        /// `x22`
        X22 = 22, "x22";
        /// `x23`
        X23 = 23, "x23";
        /// `x24`
        X24 = 24, "x24";
        /// `x25`
        X25 = 25, "x25";
        /// `x26`
        X26 = 26, "x26";
        /// `x27`
        X27 = 27, "x27";
        /// `x28`
        X28 = 28, "x28";
        /// `x29`
        X29 = 29, "x29";
        /// `x30`
        X30 = 30, "x30";
    }
}

/// In: the trap number ([`crate::Trap`]). Out: the status word.
pub const TRAP: Register = Register::X7;
/// In: the capability the trap is made on, as a slot address. Out: the
/// badge of the message received.
pub const CAPABILITY: Register = Register::X0;
/// In and out: the message header ([`crate::MessageInfo`]).
pub const INFO: Register = Register::X1;
/// In: the second capability of the traps that take two.
pub const SECOND: Register = Register::X2;
/// In: the timeout of a trap that blocks, as on x86-64
/// ([`crate::x86_64::TIMEOUT`]): a count of `CNTVCT_EL0`.
pub const TIMEOUT: Register = Register::X3;
/// In and out: the message words carried in registers, in order.
pub const WORDS: [Register; 6] = [
    Register::X4,
    Register::X5,
    Register::X6,
    Register::X8,
    Register::X9,
    Register::X10,
];
const _: () = assert!(WORDS.len() == 6 && crate::REGISTER_WORDS == 6);
/// The first register that a trap leaves as it was, as it does every
/// one after it, the stack pointer and the condition flags. `SVC`
/// overwrites none.
pub const KEPT_FROM: Register = Register::X11;

/// Where the bytes of a test image's line are
/// ([`crate::test_image::SAY`]), eight to a register.
pub const SAY: [Register; 6] = [
    Register::X1,
    Register::X2,
    Register::X3,
    Register::X4,
    Register::X5,
    Register::X6,
];
/// Where a test image's kernel puts what an expected fault was
/// ([`crate::test_image::EXPECT`]): the cause, the error, the address.
pub const FAULT: [Register; 3] = [Register::X7, Register::X2, Register::X4];

/// How many words a thread's registers are for `Thread.ReadRegisters`
/// and `Thread.WriteRegisters`: `x0` to `x30` by their number, then the
/// four below. An instruction or a stack that is no program's address
/// is refused with `BadArgument`; of the state only what a program can
/// set itself is kept.
pub const REGISTER_IMAGE: u16 = 35;
/// The word of `SP_EL0`.
pub const STACK_WORD: usize = 31;
/// The word of where the thread runs next.
pub const INSTRUCTION_WORD: usize = 32;
/// The word of the processor state.
pub const STATE_WORD: usize = 33;
/// The word of `TPIDR_EL0`, the program's own pointer to what is its
/// thread's.
pub const THREAD_WORD: usize = 34;

/// Added to the exception class (`ESR_EL1.EC`) in
/// [`crate::fault::CAUSE`]: class 0 is an instruction the processor
/// does not know, and a cause of 0 says that it was a trap.
pub const CAUSE: u64 = 0x40;
/// The bits of `ESR_EL1` that are in [`crate::fault::ERROR`]: what the
/// processor says of the fault beyond its class.
pub const ERROR_MASK: u64 = 0x01ff_ffff;
/// [`crate::fault::ERROR`] for an access at an address above every
/// program's: a translation fault at the first level, whatever the
/// access was and whether or not the kernel has anything there.
pub const OUTSIDE_ERROR: u64 = 0b00_0100;
