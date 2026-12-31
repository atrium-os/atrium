//! The floating-point and vector registers on x86-64: which of them
//! the kernel turns on, how large their saved form is, and what the
//! state a thread starts in looks like (hardware layer design §5b,
//! H3-5).
//!
//! One mask for every core and every save: x87 and SSE always, AVX
//! and AVX-512 where the processor has them whole. No supervisor
//! state. The saved form must fit the page a thread object has for
//! it, or the kernel does not boot. A saved area is always the
//! kernel's own format: nothing a user gives is ever loaded as one.

use crate::x86_64::features::control::Registers;

/// The state components the kernel may turn on, by their bit in the
/// extended control register (XCR0).
pub mod component {
    /// The x87 registers.
    pub const X87: u64 = 1 << 0;
    /// The SSE registers and their control word.
    pub const SSE: u64 = 1 << 1;
    /// The upper halves of the AVX registers.
    pub const AVX: u64 = 1 << 2;
    /// The three parts of AVX-512: mask registers, the upper halves
    /// of the first sixteen registers, and the other sixteen.
    pub const AVX_512: u64 = 1 << 5 | 1 << 6 | 1 << 7;
}

/// The bytes a thread object has for the saved form.
pub const AREA_BYTES: u32 = 4096;
/// The bytes of the part every saved form begins with, and of the
/// header after it.
pub const LEGACY_BYTES: u32 = 512 + 64;
/// The model-specific register that names the supervisor state
/// components (`IA32_XSS`). The kernel sets it to nothing.
pub const SUPERVISOR: u32 = 0xda0;
/// Where in a saved area the control word of SSE is, with its mask
/// in the upper half of the word. A processor always writes it.
pub const SSE_CONTROL_WORD: u64 = 24;
/// What that control word is in the state a thread starts in: every
/// exception masked, round to nearest.
pub const SSE_CONTROL: u64 = 0x1f80;
/// What the x87 control word, the first two bytes, is in that state.
pub const X87_CONTROL: u64 = 0x37f;
/// Where the header's second word is: the compacted form's mask.
pub const FORMAT_WORD: u64 = 520;
/// The bit that says "compacted" there.
pub const COMPACT: u64 = 1 << 63;

/// The extended control register of one core.
pub trait Extended: Registers {
    /// Read XCR0.
    fn extended(&self) -> u64;
    /// Write XCR0.
    fn set_extended(&mut self, mask: u64);
}

/// What was turned on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct State {
    /// Every component that is on: the one mask.
    pub mask: u64,
    /// The bytes of a saved area.
    pub bytes: u32,
    /// Whether areas are in the compacted form (`XSAVES`), or the
    /// standard one (a smoke build on an emulator without it).
    pub compact: bool,
}

/// Why the registers could not be turned on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refused {
    /// The processor says it cannot save x87 and SSE state.
    Basic(u64),
    /// XCR0 did not read back as written.
    Mask(u64),
    /// The supervisor components did not read back as none.
    Supervisor(u64),
    /// A saved area would have this many bytes: more than a thread
    /// has, or fewer than any area has.
    Size(u32),
}

/// The components to turn on for a processor, from what it says of
/// itself. AVX only if the processor has the instructions and can
/// save the state; AVX-512 only with AVX and all three of its parts.
#[must_use]
pub fn mask(cpuid: impl Fn(u32, u32) -> [u32; 4]) -> u64 {
    let [low, _, _, high] = cpuid(0xd, 0);
    let can_save = u64::from(high) << 32 | u64::from(low);
    let [_, _, features, _] = cpuid(1, 0);
    let [_, more, _, _] = cpuid(7, 0);
    let mut mask = component::X87 | component::SSE;
    if features >> 28 & 1 == 1 && can_save & component::AVX != 0 {
        mask |= component::AVX;
        if more >> 16 & 1 == 1 && can_save & component::AVX_512 == component::AVX_512 {
            mask |= component::AVX_512;
        }
    }
    mask
}

/// Turn the registers on for this core: XCR0 gets [`mask`], no
/// supervisor component, and both are read back; then the processor
/// is asked how large a saved area is now. `compact` is whether the
/// processor has `XSAVES`. `cpuid` asks the same processor.
///
/// # Errors
/// What did not read back, or a size that does not fit.
pub fn apply<R: Extended>(
    r: &mut R,
    cpuid: impl Fn(&R, u32, u32) -> [u32; 4],
    compact: bool,
) -> Result<State, Refused> {
    let [low, _, _, high] = cpuid(r, 0xd, 0);
    let can_save = u64::from(high) << 32 | u64::from(low);
    let basic = component::X87 | component::SSE;
    if can_save & basic != basic {
        return Err(Refused::Basic(can_save));
    }
    let mask = mask(|leaf, subleaf| cpuid(r, leaf, subleaf));
    r.set_extended(mask);
    let read = r.extended();
    if read != mask {
        return Err(Refused::Mask(read));
    }
    if compact {
        r.set_msr(SUPERVISOR, 0);
        let read = r.msr(SUPERVISOR);
        if read != 0 {
            return Err(Refused::Supervisor(read));
        }
    }
    // Asked after the mask is set: the processor answers for what is
    // on. The compacted form's size is in the second leaf.
    let [_, bytes, _, _] = cpuid(r, 0xd, u32::from(compact));
    if !(LEGACY_BYTES..=AREA_BYTES).contains(&bytes) {
        return Err(Refused::Size(bytes));
    }
    Ok(State {
        mask,
        bytes,
        compact,
    })
}

impl State {
    /// The words of the state a thread starts in that are not zero,
    /// by their byte in the area: all registers in their first state
    /// (the header's first word names none as changed), the control
    /// words as a processor has them after `FNINIT` and at reset,
    /// and in the compacted form the mask with its mark.
    #[must_use]
    pub fn first(&self) -> [(u64, u64); 3] {
        [
            (0, X87_CONTROL),
            (SSE_CONTROL_WORD, SSE_CONTROL),
            (
                FORMAT_WORD,
                if self.compact { COMPACT | self.mask } else { 0 },
            ),
        ]
    }

    /// The word of an area that is zero only if nothing was ever
    /// saved into it: the compacted form's mask, or in the standard
    /// form the SSE control word with its mask, which a processor
    /// always writes and never as zero.
    #[must_use]
    pub const fn saved_word(&self) -> u64 {
        if self.compact {
            FORMAT_WORD
        } else {
            SSE_CONTROL_WORD
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]
mod tests {
    use super::*;

    /// A processor: what it can save, whether it has AVX and
    /// AVX-512, the sizes it reports, and registers that hold what
    /// is written unless stuck.
    struct Fake {
        can_save: u64,
        avx: bool,
        avx_512: bool,
        standard_bytes: u32,
        compact_bytes: u32,
        xcr0: u64,
        stuck_xcr0: Option<u64>,
        supervisor: u64,
        stuck_supervisor: Option<u64>,
        writes: u32,
    }

    impl Fake {
        fn new(can_save: u64, avx: bool, avx_512: bool) -> Fake {
            Fake {
                can_save,
                avx,
                avx_512,
                standard_bytes: 2696,
                compact_bytes: 2440,
                xcr0: 1,
                stuck_xcr0: None,
                supervisor: 0x1800,
                stuck_supervisor: None,
                writes: 0,
            }
        }
        fn cpuid(&self) -> impl Fn(u32, u32) -> [u32; 4] + '_ {
            |leaf, subleaf| match (leaf, subleaf) {
                (0xd, 0) => [
                    self.can_save as u32,
                    self.standard_bytes,
                    0,
                    (self.can_save >> 32) as u32,
                ],
                (0xd, 1) => [0, self.compact_bytes, 0, 0],
                (1, 0) => [0, 0, u32::from(self.avx) << 28, 0],
                (7, 0) => [0, u32::from(self.avx_512) << 16, 0, 0],
                _ => [0; 4],
            }
        }
    }

    impl Registers for Fake {
        fn cr0(&self) -> u64 {
            0
        }
        fn set_cr0(&mut self, _: u64) {}
        fn cr4(&self) -> u64 {
            0
        }
        fn set_cr4(&mut self, _: u64) {}
        fn msr(&self, number: u32) -> u64 {
            assert_eq!(number, SUPERVISOR);
            self.stuck_supervisor.unwrap_or(self.supervisor)
        }
        fn set_msr(&mut self, number: u32, value: u64) {
            assert_eq!(number, SUPERVISOR);
            self.writes += 1;
            self.supervisor = value;
        }
    }

    impl Extended for Fake {
        fn extended(&self) -> u64 {
            self.stuck_xcr0.unwrap_or(self.xcr0)
        }
        fn set_extended(&mut self, mask: u64) {
            self.writes += 1;
            self.xcr0 = mask;
        }
    }

    fn run(f: &mut Fake, compact: bool) -> Result<State, Refused> {
        apply(f, |f, leaf, subleaf| f.cpuid()(leaf, subleaf), compact)
    }

    /// What is turned on is what the processor has whole, and never
    /// a component the kernel does not know.
    #[test]
    fn the_mask_is_what_the_processor_has_and_the_kernel_knows() {
        let all = 0xe7 | 1 << 9 | 1 << 11 | 1 << 17 | 1 << 18;
        for (can_save, avx, avx_512, expected) in [
            (0x3, false, false, 0x3),
            (0x7, true, false, 0x7),
            // The instructions without the state, and the state
            // without the instructions: not on.
            (0x3, true, false, 0x3),
            (0x7, false, false, 0x3),
            (0xe7, true, true, 0xe7),
            // AVX-512 needs all three of its parts, and AVX.
            (0x67, true, true, 0x7),
            (0xa7, true, true, 0x7),
            (0xc7, true, true, 0x7),
            (0xe3, false, true, 0x3),
            (0xe7, true, false, 0x7),
            // Protection keys, the shadow stack's, AMX: never.
            (all, true, true, 0xe7),
            (0xe7 | 1 << 40, true, true, 0xe7),
        ] {
            let f = Fake::new(can_save, avx, avx_512);
            assert_eq!(mask(f.cpuid()), expected, "{can_save:x} {avx} {avx_512}");
        }
    }

    /// The registers are written once each and read back; the size
    /// is the one of the form in use.
    #[test]
    fn the_mask_is_written_and_read_back_and_the_size_asked_after() {
        let mut f = Fake::new(0xe7, true, true);
        assert_eq!(
            run(&mut f, true),
            Ok(State {
                mask: 0xe7,
                bytes: 2440,
                compact: true
            })
        );
        assert_eq!((f.xcr0, f.supervisor, f.writes), (0xe7, 0, 2));
        // Without the compacted form the supervisor register is not
        // there to be touched, and the size is the standard form's.
        let mut f = Fake::new(0x7, true, false);
        assert_eq!(
            run(&mut f, false),
            Ok(State {
                mask: 0x7,
                bytes: 2696,
                compact: false
            })
        );
        assert_eq!((f.xcr0, f.supervisor, f.writes), (0x7, 0x1800, 1));
    }

    /// Each way it is refused, and nothing is written after.
    #[test]
    fn a_register_that_does_not_take_or_an_area_that_does_not_fit_is_refused() {
        let mut f = Fake::new(0xe5, true, true);
        assert_eq!(run(&mut f, true), Err(Refused::Basic(0xe5)));
        assert_eq!(f.writes, 0);
        let mut f = Fake::new(0xe7, true, true);
        f.stuck_xcr0 = Some(0x7);
        assert_eq!(run(&mut f, true), Err(Refused::Mask(0x7)));
        assert_eq!(f.writes, 1);
        let mut f = Fake::new(0xe7, true, true);
        f.stuck_xcr0 = Some(0xe7 | 1 << 9);
        assert_eq!(run(&mut f, true), Err(Refused::Mask(0xe7 | 1 << 9)));
        let mut f = Fake::new(0xe7, true, true);
        f.stuck_supervisor = Some(1 << 11);
        assert_eq!(run(&mut f, true), Err(Refused::Supervisor(1 << 11)));
        for (bytes, fits) in [
            (4096, true),
            (4097, false),
            (576, true),
            (575, false),
            (0, false),
        ] {
            for compact in [true, false] {
                let mut f = Fake::new(0xe7, true, true);
                f.compact_bytes = if compact { bytes } else { 1000 };
                f.standard_bytes = if compact { 1000 } else { bytes };
                assert_eq!(
                    run(&mut f, compact).map(|s| s.bytes),
                    if fits {
                        Ok(bytes)
                    } else {
                        Err(Refused::Size(bytes))
                    }
                );
            }
        }
    }

    /// The state a thread starts in, written out: the two control
    /// words at their reset values, no component named as changed,
    /// and the mask with its mark only in the compacted form.
    #[test]
    fn the_first_state_is_the_processors_own_after_reset() {
        let compact = State {
            mask: 0xe7,
            bytes: 2440,
            compact: true,
        };
        assert_eq!(
            compact.first(),
            [(0, 0x37f), (24, 0x1f80), (520, 0x8000_0000_0000_00e7)]
        );
        assert_eq!(compact.saved_word(), 520);
        let standard = State {
            mask: 0x7,
            bytes: 832,
            compact: false,
        };
        assert_eq!(standard.first(), [(0, 0x37f), (24, 0x1f80), (520, 0)]);
        assert_eq!(standard.saved_word(), 24);
        // The word that says "something was saved here" is not zero
        // in the first state itself, which is loaded like a saved one.
        for s in [compact, standard] {
            let word = s.saved_word();
            assert!(s.first().iter().any(|(at, w)| *at == word && *w != 0));
            // Nothing names a component as changed: the word at 512.
            assert!(s.first().iter().all(|(at, _)| *at != 512));
        }
    }
}
