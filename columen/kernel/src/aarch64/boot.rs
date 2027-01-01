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
use columen_hal::aarch64::fdt::{Ranges, Tree, CPUS, SEED};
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
    /// The devices handed to the root task, and in how many groups:
    /// none ([`Devices::NONE`]) but in a test image's group of a device
    /// that masters nothing (columen-lines.md §2).
    pub devices: Devices<'a>,
}

/// The devices of [`Given`].
#[derive(Clone, Copy, Debug)]
pub struct Devices<'a> {
    /// Their ranges, functions, and how they send interrupts.
    pub handed: &'a Handed,
    /// How many groups there are.
    pub groups: u16,
    /// How many vectors each core has for their interrupts.
    pub vectors: u8,
}

impl Devices<'_> {
    /// None: no device, no group, no vector.
    pub const NONE: Devices<'static> = Devices {
        handed: &NO_DEVICES,
        groups: 0,
        vectors: 0,
    };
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

/// How many processors, as the boot's line says it.
struct Count(usize);

impl core::fmt::Display for Count {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.0 {
            1 => f.write_str("alone"),
            n => write!(f, "with {} processors in all", n),
        }
    }
}

/// The processors the kernel has, in its numbering: those of `/cpus`
/// that PSCI starts, and the one that boots, in the tree's order; the
/// one that boots alone where the tree lists none. A processor the
/// tree lists without `psci` cannot be started, so it is left out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Processors {
    mpidr: [u64; CPUS],
    count: usize,
    boot: u8,
}

impl Processors {
    /// The processors of `tree`, with the one whose `MPIDR_EL1` is
    /// `mpidr` booting.
    ///
    /// # Errors
    /// Why not: the tree lists processors but not this one.
    pub fn of(tree: &Tree, mpidr: u64) -> Result<Processors, &'static str> {
        let own = affinity(mpidr);
        let mut p = Processors {
            mpidr: [0; CPUS],
            count: 0,
            boot: 0,
        };
        let listed = tree
            .cpus
            .iter()
            .filter(|c| c.psci || affinity(c.mpidr) == own);
        for (slot, cpu) in p.mpidr.iter_mut().zip(listed) {
            if affinity(cpu.mpidr) == own {
                p.boot = u8::try_from(p.count).map_err(|_| "too many processors")?;
            }
            *slot = cpu.mpidr;
            p.count = p.count.saturating_add(1);
        }
        if p.count == 0 {
            p.mpidr = [mpidr & 0xff_00ff_ffff; CPUS];
            p.count = 1;
        } else if !p.iter().any(|m| affinity(m) == own) {
            return Err("the core that boots is not among /cpus");
        }
        // Every core is woken by a software interrupt that names it by
        // its Aff0 in a list of sixteen (`gic::sgi`): one past that
        // would be left asleep for good.
        if p.iter().any(|m| m & 0xff >= 16) {
            return Err("a processor's Aff0 is 16 or more, which no software interrupt names");
        }
        Ok(p)
    }

    /// How many.
    #[must_use]
    pub const fn count(&self) -> usize {
        self.count
    }

    /// Which is the one that boots.
    #[must_use]
    pub const fn boot(&self) -> u8 {
        self.boot
    }

    /// The `MPIDR_EL1` affinity of core `core`, which PSCI's `CPU_ON`
    /// and the GIC's software interrupts name it by.
    #[must_use]
    pub fn mpidr(&self, core: u32) -> Option<u64> {
        let n = usize::try_from(core).ok()?;
        (n < self.count)
            .then(|| self.mpidr.get(n).copied())
            .flatten()
    }

    /// Every one's `MPIDR_EL1` affinity, in order.
    pub fn iter(&self) -> impl Iterator<Item = u64> + '_ {
        self.mpidr.iter().take(self.count).copied()
    }

    /// Each one's number at the GIC ([`affinity`]), for
    /// `rest::Found::processors`.
    #[must_use]
    pub fn affinities(&self) -> [u32; CPUS] {
        let mut a = [0; CPUS];
        for (to, from) in a.iter_mut().zip(self.iter()) {
            *to = affinity(from);
        }
        a
    }
}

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
    let processors = Processors::of(given.tree, given.mpidr).map_err(|why| {
        say!("columen: STOP {why}");
        Refused::Found(why)
    })?;
    let affinities = processors.affinities();
    let cores = affinities
        .get(..processors.count())
        .ok_or(Refused::Found("too many processors"))?;
    say!(
        "columen: arm64: {} MiB free, core {:#x} boots {}, counter at {} Hz, a timer at least {} counts ahead",
        free_bytes >> 20,
        affinity(given.mpidr),
        Count(processors.count()),
        given.rate,
        least
    );
    let found = Found {
        words: p.words(),
        free,
        free_bytes,
        notes: Notes::none(),
        processors: cores,
        boot_core: processors.boot(),
        time_hz: Some(given.rate),
        least,
        vectors: given.devices.vectors,
        groups: given.devices.groups,
        handed: given.devices.handed,
        ports: false,
        fenced: given.fenced,
        task: given.tree.file,
        seeds: seeds(&given.tree.seed),
        source: None,
        generator: given.generator.then_some("generator (rndr)"),
        times: given.times,
    };
    // The lines each group has are given by the image, once the boot's
    // result is where entries find it (`Kernel::give_lines`): here it
    // would be held on this stack a second time.
    rest::rest(p, log, found, |_, _, _| Err(Refused::Tables))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    #[test]
    fn the_processors_are_those_psci_starts_and_the_boot_one() {
        use columen_hal::aarch64::fdt::{Cpu, Cpus};
        let tree = |cpus: &[Cpu]| {
            let mut c = Cpus::none();
            for cpu in cpus {
                c.push(*cpu).unwrap();
            }
            Tree {
                cpus: c,
                ..empty_tree()
            }
        };
        let psci = |mpidr| Cpu { mpidr, psci: true };
        // None listed: the boot core alone.
        let alone = Processors::of(&tree(&[]), 0x8000_0003).unwrap();
        assert_eq!(
            (alone.count(), alone.boot(), alone.mpidr(0)),
            (1, 0, Some(3))
        );
        // Two and one that PSCI does not start; booting on the second.
        let t = tree(&[
            psci(0),
            Cpu {
                mpidr: 1,
                psci: false,
            },
            psci(0x100),
        ]);
        let p = Processors::of(&t, 0x8000_0100).unwrap();
        assert_eq!((p.count(), p.boot()), (2, 1));
        assert_eq!(
            (p.mpidr(0), p.mpidr(1), p.mpidr(2)),
            (Some(0), Some(0x100), None)
        );
        assert_eq!(&p.affinities()[..2], &[0, 0x100]);
        // The boot core without `psci` is one all the same.
        let p = Processors::of(&t, 0x8000_0001).unwrap();
        assert_eq!((p.count(), p.boot()), (3, 1));
        // Not listed at all.
        assert!(Processors::of(&t, 0x8000_0002).is_err());
        // One that no software interrupt can name, listed or alone.
        assert!(Processors::of(&tree(&[psci(0), psci(0x10)]), 0x8000_0000).is_err());
        assert!(Processors::of(&tree(&[]), 0x8000_0011).is_err());
    }

    fn empty_tree() -> Tree {
        Tree {
            size: 0,
            memory: Ranges::none(),
            reserved: Ranges::none(),
            smc: None,
            seed: ([0; SEED], 0),
            seed_at: (0, 0),
            file: None,
            cpus: columen_hal::aarch64::fdt::Cpus::none(),
        }
    }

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
            cpus: columen_hal::aarch64::fdt::Cpus::none(),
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
