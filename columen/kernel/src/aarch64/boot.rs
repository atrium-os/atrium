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
use crate::rest::{self, Found, Notes, Refused, Seeds};
use columen_core::Owned;
use columen_hal::aarch64::fdt::{Ranges, Tree, SEED};
use columen_hal::memory::{self, Free, Region, CONVENTIONAL, WRITE_BACK};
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
    /// What of memory the image keeps for itself, as base and length:
    /// the image and the tree's own bytes. The first program's file may
    /// lie in none of it.
    pub kept: &'a [(u64, u64)],
}

/// What is wrong with where the tree says the first program's file is
/// (C-SD-2, arm64's part), or nothing: it is to be some bytes that do
/// not wrap, all in one range of `/memory`, in no reservation and in
/// nothing the image keeps. Else the kernel would read a root task from
/// wherever `/chosen` points, a device's registers among it.
#[must_use]
pub fn file_wrong(
    (base, bytes): (u64, u64),
    tree: &Tree,
    kept: &[(u64, u64)],
) -> Option<&'static str> {
    let Some(end) = base.checked_add(bytes) else {
        return Some("the first program's file wraps");
    };
    if bytes == 0 {
        return Some("the first program's file is empty");
    }
    let inside = tree
        .memory
        .iter()
        .any(|(from, n)| from <= base && from.checked_add(n).is_some_and(|to| end <= to));
    if !inside {
        return Some("the first program's file is not in one range of memory");
    }
    let meets = |(from, n): (u64, u64)| from < end && base < from.saturating_add(n);
    if tree.reserved.iter().any(meets) {
        return Some("the first program's file is in reserved memory");
    }
    if kept.iter().copied().any(meets) {
        return Some("the first program's file is in the image or the tree");
    }
    None
}

/// Why the boot stopped, after a line that says so: the general half's
/// reasons, arm64's own among them as [`Refused::Found`]. The same
/// type, so that what [`rest::rest`] returns is returned as it is, with
/// no copy of the kernel on the boot's stack.
pub type Stopped = Refused;

/// What the boot made: what the general half makes (the kernel, the
/// root task's first objects, what it is told), returned as it is,
/// without a copy on a stack that holds it already.
pub type Booted<W> = rest::Made<W>;

/// No device memory for the root task yet: a constant, not a frame's
/// worth of the boot's stack.
const NO_DEVICES: Handed = Handed::none();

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

/// The least lead of a timer here ([`rest::least_ahead`]).
fn least_ahead<P: Platform>(p: &mut P, hz: u64) -> u64 {
    rest::least_ahead(hz, || {
        let from = p.time();
        p.timer_off();
        p.time().wrapping_sub(from)
    })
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
    if let Some(wrong) = given
        .tree
        .file
        .and_then(|file| file_wrong(file, given.tree, given.kept))
    {
        say!("columen: STOP {wrong}");
        return Err(Refused::Found(wrong));
    }
    if given.rate == 0 {
        say!("columen: STOP the counter's rate is not set");
        return Err(Refused::Found("the counter's rate is not set"));
    }
    let free = free(given.free).map_err(|e| {
        say!("columen: STOP the free memory cannot be counted: {e:?}");
        Refused::Found("the free memory cannot be counted")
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
        handed: &NO_DEVICES,
        fenced: given.fenced,
        task: given.tree.file,
        seeds: seeds(&given.tree.seed),
        source: None,
        generator: given.generator.then_some("generator (rndr)"),
        times: given.times,
    };
    rest::rest(p, log, found, |_, _, _| Err(Refused::Tables))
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

    #[test]
    fn a_file_where_no_program_may_be_is_refused() {
        let mut memory = Ranges::none();
        memory.push(0x4000_0000, 0x4000_0000).unwrap();
        memory.push(0x1_0000_0000, 0x1000_0000).unwrap();
        let mut reserved = Ranges::none();
        reserved.push(0x4900_0000, 0x2000).unwrap();
        let tree = Tree {
            size: 0x1000,
            memory,
            reserved,
            smc: Some(true),
            seed: ([0; SEED], 0),
            seed_at: (0, 0),
            file: None,
        };
        let kept = [(0x4008_0000, 0x20_0000), (0x7fe0_0000, 0x1000)];
        let wrong = |file| file_wrong(file, &tree, &kept);
        assert_eq!(wrong((0x7f00_0000, 0x1_2345)), None);
        assert_eq!(wrong((0x1_0000_0000, 0x1000)), None);
        for (file, why) in [
            ((0x7f00_0000, 0), "empty"),
            ((u64::MAX - 0xff, 0x1000), "wraps"),
            // A device's registers, and memory that is not there.
            ((0x0900_0000, 0x1000), "not in one range"),
            ((0x8000_0000, 0x1000), "not in one range"),
            // Over the end of a range, and over the gap to the next.
            ((0x7fff_f000, 0x2000), "not in one range"),
            ((0x48ff_f000, 0x2000), "reserved"),
            ((0x4010_0000, 0x1000), "the image or the tree"),
            ((0x7fdf_f800, 0x1000), "the image or the tree"),
        ] {
            let said = wrong(file).unwrap_or("nothing");
            assert!(said.contains(why), "{file:x?}: {said}");
        }
    }
}
