//! arm64's half of the boot (the note on arm64, "The boot in two
//! halves"): from what the image found of the machine to one
//! [`rest::Found`], and the rest of the boot over it.
//!
//! The image has read the device tree (`columen_hal::aarch64::fdt`),
//! taken the image and the tree out of its memory
//! (`columen_hal::aarch64::tables::handed`), read the counter's rate
//! and checked the processor. What is decided here is what every
//! arm64 machine shares: the free memory as the kernel counts it, the
//! processors by the number the GIC knows them by, the firmware's
//! random bytes split between the kernel and the root task, the least
//! lead of a timer, and the frames no object may lie over.

use crate::aarch64::Platform;
use crate::handed::Handed;
use crate::rest::Told;
use crate::rest::{self, Found, Notes, Refused, Seeds};
use columen_core::{Fault, Header, Kernel, Owned};
use columen_hal::aarch64::fdt::{Ranges, Tree, SEED};
use columen_hal::memory::{self, Free, Region, CONVENTIONAL, WRITE_BACK};
use columen_hal::ram::Ram;
use core::fmt::Write;

/// What the image found, each part checked there.
#[derive(Debug)]
pub struct Given<'a> {
    /// What the device tree says.
    pub tree: &'a Tree,
    /// The memory to hand out: the tree's, without its reservations,
    /// the image and the tree itself.
    pub free: &'a Ranges,
    /// This core's `MPIDR_EL1`.
    pub mpidr: u64,
    /// The counter's rate (`CNTFRQ_EL0`), 0 where the firmware left it
    /// unset.
    pub rate: u64,
    /// Whether the processor has `RNDR`
    /// (`columen_hal::aarch64::control::has_random`).
    pub generator: bool,
    /// The interrupt controller's frames, which are the kernel's own
    /// (A64-5): never part of an object.
    pub fenced: &'a [Owned],
    /// When the kernel was entered and when its tables were checked.
    pub times: [u64; 2],
}

/// Why the boot stopped, after a line that says so.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stopped {
    /// What was found cannot be (`rest::Found::check`).
    Found(&'static str),
    /// The counter's rate is not set.
    NoRate,
    /// The free memory could not be counted.
    Map(memory::Error),
    /// Not enough free memory for the kernel's own objects.
    NoMemory,
    /// Too much free memory would be handed to nobody: this many bytes.
    Lost(u64),
    /// No random numbers: neither the processor's nor enough of the
    /// firmware's.
    NoRandom,
    /// The page tables could not be reached.
    Tables,
    /// The kernel proper refused its boot.
    Kernel(Fault),
}

impl From<Refused> for Stopped {
    fn from(r: Refused) -> Stopped {
        match r {
            Refused::Found(why) => Stopped::Found(why),
            Refused::NoMemory => Stopped::NoMemory,
            Refused::Lost(bytes) => Stopped::Lost(bytes),
            Refused::NoRandom => Stopped::NoRandom,
            Refused::Tables => Stopped::Tables,
            Refused::Kernel(f) => Stopped::Kernel(f),
        }
    }
}

/// What the boot made.
#[derive(Debug)]
pub struct Booted<W: columen_hal::ram::Words> {
    /// The kernel.
    pub kernel: Kernel<Ram<W>>,
    /// The root task's CNode.
    pub root: Header,
    /// Random words for the root task. They share no input with the
    /// kernel's key.
    pub seed: [u64; 4],
    /// What the root task will be told.
    pub told: Told,
    /// Bytes of free memory there were.
    pub free: u64,
    /// Bytes the kernel took for its own objects.
    pub taken: u64,
    /// Blocks of memory handed to the root task, and their bytes.
    pub handed: (usize, u64),
    /// Bytes of free memory in no block.
    pub lost: u64,
}

/// The least time ahead for which a core's timer is set, in
/// microseconds, as on x86-64: more than the way from that write to a
/// program's first instruction.
pub const LEAST_AHEAD_MICROS: u64 = 5;

/// The same in times as long as this machine takes to read the counter
/// and write the timer; the larger of the two holds.
pub const LEAST_AHEAD_WRITES: u64 = 8;

/// The number a core is known by at the GIC, in the kernel's
/// numbering: its four affinity fields, `Aff3.Aff2.Aff1.Aff0`.
#[must_use]
pub const fn affinity(mpidr: u64) -> u32 {
    let low = mpidr & 0x00ff_ffff;
    let high = (mpidr >> 32) & 0xff;
    // Both fit: 24 bits and 8 above them.
    #[allow(clippy::as_conversions, clippy::cast_possible_truncation)]
    {
        (low | high << 24) as u32
    }
}

/// The firmware's `rng-seed`, its first 32 bytes for the kernel's key
/// and the next 32 for the root task: given only where there are all
/// 64. On arm64 they are enough alone, where the processor has no
/// generator, and the boot then says so each time.
#[must_use]
pub fn seeds(seed: &([u8; SEED], usize)) -> Seeds {
    let (bytes, count) = seed;
    let mut words = [0u64; 8];
    for (word, chunk) in words.iter_mut().zip(bytes.as_chunks::<8>().0) {
        *word = u64::from_le_bytes(*chunk);
    }
    let [k0, k1, k2, k3, t0, t1, t2, t3] = words;
    let given = *count >= SEED;
    Seeds {
        kernel: if given { [k0, k1, k2, k3] } else { [0; 4] },
        task: if given { [t0, t1, t2, t3] } else { [0; 4] },
        given,
        enough: true,
    }
}

/// The free memory as the kernel counts it: each range ordinary,
/// write-back memory.
///
/// # Errors
/// [`memory::Error`], where a range cannot be counted.
pub fn free(ranges: &Ranges) -> Result<Free, memory::Error> {
    Free::from_regions(ranges.iter().map(|(base, bytes)| Region {
        base,
        bytes,
        kind: CONVENTIONAL,
        attributes: WRITE_BACK,
    }))
}

/// The least lead of a timer here, in counts: from the middle one of
/// a few writes that leave the timer off.
fn least_ahead<P: Platform>(p: &mut P, hz: u64) -> u64 {
    let mut took = [0u64; 5];
    for one in &mut took {
        let from = p.time();
        p.timer_off();
        *one = p.time().wrapping_sub(from);
    }
    took.sort_unstable();
    let [_, _, middle, ..] = took;
    (LEAST_AHEAD_MICROS.saturating_mul(hz) / 1_000_000)
        .max(LEAST_AHEAD_WRITES.saturating_mul(middle))
}

/// Boot on what the image found: one core, the one that runs.
///
/// # Errors
/// [`Stopped`], after a line that says why.
pub fn boot<P: Platform>(
    p: &mut P,
    log: &mut impl Write,
    given: &Given<'_>,
) -> Result<Booted<P::Words>, Stopped> {
    macro_rules! say {
        ($($arg:tt)*) => { let _ = writeln!(log, $($arg)*); };
    }
    if given.rate == 0 {
        say!("columen: STOP the counter's rate is not set");
        return Err(Stopped::NoRate);
    }
    let free = free(given.free).map_err(|e| {
        say!("columen: STOP the free memory cannot be counted: {e:?}");
        Stopped::Map(e)
    })?;
    let free_bytes = free.bytes();
    let least = least_ahead(p, given.rate);
    let core = [affinity(given.mpidr)];
    say!(
        "columen: arm64: {} MiB free, core {:#x} boots alone, counter at {} Hz, a timer at least {} counts ahead",
        free_bytes >> 20,
        affinity(given.mpidr),
        given.rate,
        least
    );
    let handed = Handed::none();
    let found = Found {
        words: p.words(),
        free,
        free_bytes,
        notes: Notes::none(),
        processors: &core,
        boot_core: 0,
        time_hz: Some(given.rate),
        least,
        vectors: 0,
        groups: 0,
        handed: &handed,
        fenced: given.fenced,
        task: None,
        seeds: seeds(&given.tree.seed),
        source: None,
        generator: given.generator.then_some("generator (rndr)"),
        times: given.times,
    };
    let made = rest::rest(p, log, found, |_, _, _| Err(Refused::Tables))?;
    Ok(Booted {
        kernel: made.kernel,
        root: made.root,
        seed: made.seed,
        told: made.told,
        free: free_bytes,
        taken: made.taken,
        handed: (made.blocks, made.handed),
        lost: made.lost,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    #[test]
    fn affinity_packs_the_four_fields() {
        assert_eq!(affinity(0x8000_0000), 0);
        assert_eq!(affinity(0x0000_00ab_8001_0203), 0xab01_0203);
    }

    #[test]
    fn a_seed_is_given_only_whole() {
        let mut bytes = [0u8; SEED];
        for (n, b) in bytes.iter_mut().enumerate() {
            *b = u8::try_from(n).unwrap();
        }
        let s = seeds(&(bytes, SEED));
        assert!(s.given && s.enough);
        assert_eq!(s.kernel[0], 0x0706_0504_0302_0100);
        assert_eq!(s.task[0], 0x2726_2524_2322_2120);
        let short = seeds(&(bytes, SEED - 1));
        assert!(!short.given);
        assert_eq!((short.kernel, short.task), ([0; 4], [0; 4]));
    }

    #[test]
    fn free_ranges_are_counted_whole() {
        let mut r = Ranges::none();
        r.push(0x4020_0000, 0x3fc0_0000).unwrap();
        assert_eq!(free(&r).unwrap().bytes(), 0x3fc0_0000);
    }
}
