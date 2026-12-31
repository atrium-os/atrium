//! What the boot needs of a flattened device tree (Devicetree
//! Specification, chapter 5): where the memory is (the `reg` of every
//! `memory` node under the root), what of it is reserved (the
//! reservation block), the firmware's conduit (`/psci`'s `method`) and
//! the seed for the kernel's randomness (`/chosen`'s `rng-seed`), and
//! `/reserved-memory`'s ranges with the reservation block's. What the
//! firmware alone knows: no device is taken from a tree (decided 30
//! December: devices are described in Columen's own format). Written
//! from the public specification. Every length, depth and count is
//! bounded, and a tree that contradicts itself is refused. Read from bytes the caller holds, every offset
//! and length checked: a tree that does not hold together is refused
//! whole, never half believed.

/// The most ranges of memory read.
pub const MOST: usize = 16;

/// Ranges of memory, `(base, bytes)`: the first `count` mean anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ranges {
    ranges: [(u64, u64); MOST],
    count: usize,
}

impl Ranges {
    /// No ranges.
    #[must_use]
    pub const fn none() -> Ranges {
        Ranges {
            ranges: [(0, 0); MOST],
            count: 0,
        }
    }

    /// One more range; none for no bytes.
    ///
    /// # Errors
    /// [`Wrong::TooMany`] past [`MOST`].
    pub fn push(&mut self, base: u64, bytes: u64) -> Result<(), Wrong> {
        if bytes == 0 {
            return Ok(());
        }
        let slot = self.ranges.get_mut(self.count).ok_or(Wrong::TooMany)?;
        *slot = (base, bytes);
        self.count = self.count.checked_add(1).ok_or(Wrong::TooMany)?;
        Ok(())
    }

    /// The ranges.
    pub fn iter(&self) -> impl Iterator<Item = (u64, u64)> + Clone + '_ {
        self.ranges.iter().take(self.count).copied()
    }
}

/// The most processors read.
pub const CPUS: usize = 8;

/// One processor of `/cpus`: its `reg`, the affinity fields of its
/// `MPIDR_EL1` (bits 0 to 23 and 32 to 39), and whether it is started
/// by PSCI (`enable-method` `psci`), as every one but the boot
/// processor must be to be started at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Cpu {
    /// Its `reg`.
    pub mpidr: u64,
    /// Whether its `enable-method` is `psci`.
    pub psci: bool,
}

/// The processors of `/cpus` that are there: every `cpu` node whose
/// `status`, if it has one, is `okay`. In the tree's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cpus {
    cpus: [Cpu; CPUS],
    count: usize,
}

impl Cpus {
    /// None.
    #[must_use]
    pub const fn none() -> Cpus {
        Cpus {
            cpus: [Cpu {
                mpidr: 0,
                psci: false,
            }; CPUS],
            count: 0,
        }
    }

    /// One more.
    ///
    /// # Errors
    /// [`Wrong::TooMany`] past [`CPUS`]; [`Wrong::Shape`] for a `reg`
    /// that another has, or with bits no affinity has.
    pub fn push(&mut self, cpu: Cpu) -> Result<(), Wrong> {
        if cpu.mpidr & !0xff_00ff_ffff != 0 || self.iter().any(|c| c.mpidr == cpu.mpidr) {
            return Err(Wrong::Shape);
        }
        let slot = self.cpus.get_mut(self.count).ok_or(Wrong::TooMany)?;
        *slot = cpu;
        self.count = self.count.checked_add(1).ok_or(Wrong::TooMany)?;
        Ok(())
    }

    /// The processors.
    pub fn iter(&self) -> impl Iterator<Item = Cpu> + Clone + '_ {
        self.cpus.iter().take(self.count).copied()
    }
}

/// What the boot reads of the tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tree {
    /// The tree's own size in bytes, which is kept out of free memory.
    pub size: u64,
    /// Every `memory` node's ranges.
    pub memory: Ranges,
    /// The reservation block's ranges.
    pub reserved: Ranges,
    /// `/psci`'s `method`: `Some(true)` for `smc`, `Some(false)` for
    /// `hvc`, none if the tree does not say.
    pub smc: Option<bool>,
    /// `/chosen`'s `rng-seed`, its first [`SEED`] bytes, and how many.
    pub seed: ([u8; SEED], usize),
    /// Where `rng-seed`'s value lies in the tree, from its start, and
    /// its length: all of it is written over with zeros once read
    /// ([`wipe`]), so that nothing after the boot finds the key's
    /// bytes there. `(0, 0)` where there is none.
    pub seed_at: (u64, u64),
    /// The first program's file, where the loader left it: `/chosen`'s
    /// `linux,initrd-start` and `linux,initrd-end`, as its base and its
    /// length; none unless both are there and it is not empty. It is
    /// kept out of free memory.
    pub file: Option<(u64, u64)>,
    /// `/cpus`' processors.
    pub cpus: Cpus,
}

/// The aligned words to write to clear `bytes` bytes at `offset` from
/// a tree's start, itself 8-aligned: each word's offset and the mask
/// of its bits to keep (`word & keep`), in order.
pub fn wipe(offset: u64, bytes: u64) -> impl Iterator<Item = (u64, u64)> {
    let end = offset.saturating_add(bytes);
    let first = offset & !7;
    let words = end.saturating_sub(first).div_ceil(8);
    (0..words).map(move |n| {
        let at = first.saturating_add(n.saturating_mul(8));
        let mut keep = 0u64;
        for byte in 0..8u64 {
            let place = at.saturating_add(byte);
            if place < offset || place >= end {
                keep |= 0xff << byte.saturating_mul(8);
            }
        }
        (at, keep)
    })
}

/// The most bytes of `rng-seed` kept.
pub const SEED: usize = 64;

/// Why a tree was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wrong {
    /// Not a tree: the magic is not there.
    Magic,
    /// A version this reader does not know (before 16).
    Version,
    /// An offset or a length beyond the tree, or a token where none
    /// belongs.
    Shape,
    /// `#address-cells` or `#size-cells` other than 1 or 2.
    Cells,
    /// More ranges than [`MOST`].
    TooMany,
}

const MAGIC: u32 = 0xd00d_feed;
const BEGIN_NODE: u32 = 1;
const END_NODE: u32 = 2;
const PROP: u32 = 3;
const NOP: u32 = 4;
const END: u32 = 9;

fn word(blob: &[u8], at: usize) -> Result<u32, Wrong> {
    let end = at.checked_add(4).ok_or(Wrong::Shape)?;
    let bytes = blob.get(at..end).ok_or(Wrong::Shape)?;
    let mut b = [0u8; 4];
    b.copy_from_slice(bytes);
    Ok(u32::from_be_bytes(b))
}

fn at_word(blob: &[u8], at: usize) -> Result<usize, Wrong> {
    usize::try_from(word(blob, at)?).map_err(|_| Wrong::Shape)
}

fn align4(n: usize) -> Result<usize, Wrong> {
    n.checked_add(3).map(|n| n & !3).ok_or(Wrong::Shape)
}

/// The bytes of a NUL-ended string at `at`, without the NUL.
fn string(blob: &[u8], at: usize) -> Result<&[u8], Wrong> {
    let rest = blob.get(at..).ok_or(Wrong::Shape)?;
    let end = rest.iter().position(|&b| b == 0).ok_or(Wrong::Shape)?;
    rest.get(..end).ok_or(Wrong::Shape)
}

/// A number of `cells` 32-bit cells, big-endian.
fn number(value: &[u8], cells: usize) -> Result<u64, Wrong> {
    let mut n: u64 = 0;
    for i in 0..cells {
        let w = word(value, i.checked_mul(4).ok_or(Wrong::Shape)?)?;
        n = n.checked_shl(32).ok_or(Wrong::Shape)? | u64::from(w);
    }
    Ok(n)
}

fn cells(value: &[u8]) -> Result<usize, Wrong> {
    match word(value, 0)? {
        1 => Ok(1),
        2 => Ok(2),
        _ => Err(Wrong::Cells),
    }
}

/// The `(address, size)` pairs of a `reg` into `into`.
fn regs(value: &[u8], address: usize, size: usize, into: &mut Ranges) -> Result<(), Wrong> {
    let step = address
        .checked_add(size)
        .and_then(|c| c.checked_mul(4))
        .ok_or(Wrong::Shape)?;
    for pair in value.chunks(step) {
        if pair.len() != step {
            return Err(Wrong::Shape);
        }
        let base = number(pair, address)?;
        let bytes = number(
            pair.get(address.checked_mul(4).ok_or(Wrong::Shape)?..)
                .ok_or(Wrong::Shape)?,
            size,
        )?;
        into.push(base, bytes)?;
    }
    Ok(())
}

/// Read what the boot needs of the tree in `blob`, which holds at least
/// the tree's first bytes (its header says how many it has).
///
/// # Errors
/// [`Wrong`]: the tree is refused whole.
pub fn read(blob: &[u8]) -> Result<Tree, Wrong> {
    if word(blob, 0)? != MAGIC {
        return Err(Wrong::Magic);
    }
    let size = at_word(blob, 4)?;
    let blob = blob.get(..size).ok_or(Wrong::Shape)?;
    let structure = at_word(blob, 8)?;
    let strings = at_word(blob, 12)?;
    let reservations = at_word(blob, 16)?;
    if word(blob, 20)? < 16 {
        return Err(Wrong::Version);
    }

    let mut reserved = Ranges::none();
    let mut at = reservations;
    loop {
        let base = number(blob.get(at..).ok_or(Wrong::Shape)?, 2)?;
        let bytes = number(
            blob.get(at.checked_add(8).ok_or(Wrong::Shape)?..)
                .ok_or(Wrong::Shape)?,
            2,
        )?;
        if base == 0 && bytes == 0 {
            break;
        }
        reserved.push(base, bytes)?;
        at = at.checked_add(16).ok_or(Wrong::Shape)?;
    }

    let mut memory = Ranges::none();
    let (mut address_cells, mut size_cells) = (2, 1);
    let mut depth: u32 = 0;
    // Which node under the root is open, of those read.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Node {
        Other,
        Memory,
        Chosen,
        Psci,
        Reserved,
        Cpus,
    }
    let mut node = Node::Other;
    // `/reserved-memory`'s own cells, for its children's `reg`.
    let (mut reserved_address, mut reserved_size) = (2, 1);
    let mut smc = None;
    let mut seed = ([0u8; SEED], 0);
    let mut seed_at = (0, 0);
    let (mut file_start, mut file_end) = (None, None);
    let mut cpus = Cpus::none();
    // `/cpus`' `#address-cells`, for its children's `reg`.
    let mut cpu_cells = 1;
    // The `cpu` node open under `/cpus`: its `reg`, whether it says
    // `psci`, whether it is there.
    #[derive(Clone, Copy)]
    struct Open {
        cpu: bool,
        reg: Option<u64>,
        psci: bool,
        okay: bool,
    }
    let mut open = None;
    let mut at = structure;
    loop {
        let token = word(blob, at)?;
        at = at.checked_add(4).ok_or(Wrong::Shape)?;
        match token {
            BEGIN_NODE => {
                let name = string(blob, at)?;
                at = align4(
                    at.checked_add(name.len())
                        .and_then(|n| n.checked_add(1))
                        .ok_or(Wrong::Shape)?,
                )?;
                depth = depth.checked_add(1).ok_or(Wrong::Shape)?;
                if depth == 2 {
                    node = match name {
                        b"chosen" => Node::Chosen,
                        b"psci" => Node::Psci,
                        b"cpus" => Node::Cpus,
                        b"reserved-memory" => {
                            (reserved_address, reserved_size) = (address_cells, size_cells);
                            Node::Reserved
                        }
                        n if n == b"memory" || n.starts_with(b"memory@") => Node::Memory,
                        _ => Node::Other,
                    };
                }
                if depth == 3 && node == Node::Cpus {
                    open = Some(Open {
                        cpu: name == b"cpu" || name.starts_with(b"cpu@"),
                        reg: None,
                        psci: false,
                        okay: true,
                    });
                }
                if depth > 64 {
                    return Err(Wrong::Shape);
                }
            }
            END_NODE => {
                if depth == 3 {
                    if let Some(o) = open.take().filter(|o| o.cpu && o.okay) {
                        let mpidr = o.reg.ok_or(Wrong::Shape)?;
                        cpus.push(Cpu {
                            mpidr,
                            psci: o.psci,
                        })?;
                    }
                }
                depth = depth.checked_sub(1).ok_or(Wrong::Shape)?;
                if depth < 2 {
                    node = Node::Other;
                }
            }
            PROP => {
                let length = at_word(blob, at)?;
                let name = string(
                    blob,
                    strings
                        .checked_add(at_word(blob, at.checked_add(4).ok_or(Wrong::Shape)?)?)
                        .ok_or(Wrong::Shape)?,
                )?;
                let from = at.checked_add(8).ok_or(Wrong::Shape)?;
                let to = from.checked_add(length).ok_or(Wrong::Shape)?;
                let value = blob.get(from..to).ok_or(Wrong::Shape)?;
                at = align4(to)?;
                if depth == 1 && name == b"#address-cells" {
                    address_cells = cells(value)?;
                } else if depth == 1 && name == b"#size-cells" {
                    size_cells = cells(value)?;
                } else if depth == 2 && node == Node::Psci && name == b"method" {
                    smc = match value {
                        b"smc\0" => Some(true),
                        b"hvc\0" => Some(false),
                        _ => return Err(Wrong::Shape),
                    };
                } else if depth == 2 && node == Node::Chosen && name == b"rng-seed" {
                    let kept = value.len().min(SEED);
                    if let (Some(to), Some(from)) = (seed.0.get_mut(..kept), value.get(..kept)) {
                        to.copy_from_slice(from);
                    }
                    seed.1 = kept;
                    seed_at = (
                        u64::try_from(from).map_err(|_| Wrong::Shape)?,
                        u64::try_from(length).map_err(|_| Wrong::Shape)?,
                    );
                } else if depth == 2 && node == Node::Chosen && name == b"linux,initrd-start" {
                    file_start = Some(one_or_two(value)?);
                } else if depth == 2 && node == Node::Chosen && name == b"linux,initrd-end" {
                    file_end = Some(one_or_two(value)?);
                } else if depth == 2 && node == Node::Reserved && name == b"#address-cells" {
                    reserved_address = cells(value)?;
                } else if depth == 2 && node == Node::Reserved && name == b"#size-cells" {
                    reserved_size = cells(value)?;
                } else if depth == 2 && node == Node::Memory && name == b"reg" {
                    regs(value, address_cells, size_cells, &mut memory)?;
                } else if depth == 2 && node == Node::Cpus && name == b"#address-cells" {
                    cpu_cells = cells(value)?;
                } else if depth == 3 && node == Node::Cpus {
                    let Some(o) = open.as_mut() else {
                        return Err(Wrong::Shape);
                    };
                    match name {
                        b"reg" => {
                            let width = cpu_cells.checked_mul(4).ok_or(Wrong::Shape)?;
                            if value.len() != width {
                                return Err(Wrong::Shape);
                            }
                            o.reg = Some(number(value, cpu_cells)?);
                        }
                        b"enable-method" => o.psci = value == b"psci\0",
                        b"status" => o.okay = value == b"okay\0" || value == b"ok\0",
                        _ => {}
                    }
                } else if depth == 3 && node == Node::Reserved && name == b"reg" {
                    regs(value, reserved_address, reserved_size, &mut reserved)?;
                }
            }
            NOP => {}
            END => break,
            _ => return Err(Wrong::Shape),
        }
    }
    if depth != 0 {
        return Err(Wrong::Shape);
    }
    // A tree that contradicts itself: memory that wraps, or two ranges
    // of memory over the same bytes.
    for (n, (base, bytes)) in memory.iter().enumerate() {
        let end = base.checked_add(bytes).ok_or(Wrong::Shape)?;
        for (other, length) in memory.iter().skip(n.saturating_add(1)) {
            if base < other.saturating_add(length) && other < end {
                return Err(Wrong::Shape);
            }
        }
    }
    for (base, bytes) in reserved.iter() {
        base.checked_add(bytes).ok_or(Wrong::Shape)?;
    }
    let file = match (file_start, file_end) {
        (Some(start), Some(end)) if end > start => Some((start, end.wrapping_sub(start))),
        (Some(_), Some(_)) => return Err(Wrong::Shape),
        _ => None,
    };
    Ok(Tree {
        cpus,
        file,
        size: u64::try_from(size).map_err(|_| Wrong::Shape)?,
        memory,
        reserved,
        smc,
        seed,
        seed_at,
    })
}

/// A number of one cell or two, as `/chosen`'s may be.
fn one_or_two(value: &[u8]) -> Result<u64, Wrong> {
    match value.len() {
        4 => number(value, 1),
        8 => number(value, 2),
        _ => Err(Wrong::Shape),
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use super::*;

    /// A tree made by hand into `out`: the root with its cells, a
    /// `memory@40000000` node with `regs`, a `cpus` node, one
    /// reservation. Its length.
    fn tree(out: &mut [u8; 2048], regs: &[(u64, u64)], address_cells: u32) -> usize {
        let mut s = [0u8; 1536];
        let mut n = 0;
        let mut put = |s: &mut [u8; 1536], w: u32| {
            s[n..n + 4].copy_from_slice(&w.to_be_bytes());
            n += 4;
        };
        // Strings: "#address-cells\0#size-cells\0reg\0device_type\0"
        let strings = b"#address-cells\0#size-cells\0reg\0device_type\0method\0rng-seed\0linux,initrd-start\0linux,initrd-end\0enable-method\0status\0";
        put(&mut s, BEGIN_NODE);
        put(&mut s, 0); // "" padded
        put(&mut s, PROP);
        put(&mut s, 4);
        put(&mut s, 0);
        put(&mut s, address_cells);
        put(&mut s, PROP);
        put(&mut s, 4);
        put(&mut s, 15);
        put(&mut s, 2);
        put(&mut s, BEGIN_NODE);
        for chunk in b"memory@40000000\0".chunks(4) {
            let mut b = [0u8; 4];
            b[..chunk.len()].copy_from_slice(chunk);
            put(&mut s, u32::from_be_bytes(b));
        }
        put(&mut s, PROP);
        put(
            &mut s,
            u32::try_from(regs.len()).unwrap() * (address_cells + 2) * 4,
        );
        put(&mut s, 27);
        let half = |v: u64, high: bool| {
            u32::try_from(if high { v >> 32 } else { v & 0xffff_ffff }).unwrap()
        };
        for &(base, bytes) in regs {
            if address_cells == 2 {
                put(&mut s, half(base, true));
            }
            put(&mut s, half(base, false));
            put(&mut s, half(bytes, true));
            put(&mut s, half(bytes, false));
        }
        put(&mut s, END_NODE);
        put(&mut s, BEGIN_NODE);
        put(&mut s, u32::from_be_bytes(*b"cpus"));
        put(&mut s, 0);
        // One cell of address, none of size; three processors, the
        // third not there.
        for w in [PROP, 4, 0, 1, PROP, 4, 15, 0] {
            put(&mut s, w);
        }
        for (name, reg, status) in [
            (*b"0\0\0\0", 0, None),
            (*b"101\0", 0x101, None),
            (*b"2\0\0\0", 2, Some(*b"off\0")),
        ] {
            for w in [
                BEGIN_NODE,
                u32::from_be_bytes(*b"cpu@"),
                u32::from_be_bytes(name),
            ] {
                put(&mut s, w);
            }
            for w in [
                PROP,
                4,
                27,
                reg,
                PROP,
                5,
                95,
                u32::from_be_bytes(*b"psci"),
                0,
            ] {
                put(&mut s, w);
            }
            if let Some(status) = status {
                for w in [PROP, 4, 109, u32::from_be_bytes(status)] {
                    put(&mut s, w);
                }
            }
            put(&mut s, END_NODE);
        }
        put(&mut s, END_NODE);
        // /psci, method "smc".
        for w in [BEGIN_NODE, u32::from_be_bytes(*b"psci"), 0, PROP, 4, 43] {
            put(&mut s, w);
        }
        put(&mut s, u32::from_be_bytes(*b"smc\0"));
        put(&mut s, END_NODE);
        // /chosen, a seed of five bytes.
        for w in [
            BEGIN_NODE,
            u32::from_be_bytes(*b"chos"),
            u32::from_be_bytes(*b"en\0\0"),
            PROP,
            5,
            50,
        ] {
            put(&mut s, w);
        }
        put(&mut s, u32::from_be_bytes([1, 2, 3, 4]));
        put(&mut s, u32::from_be_bytes([5, 0, 0, 0]));
        // The first program's file: a start of two cells, an end of one.
        for w in [PROP, 8, 59, 0, 0x7000_0000, PROP, 4, 78, 0x7000_1234] {
            put(&mut s, w);
        }
        put(&mut s, END_NODE);
        // /reserved-memory, two cells of each, one child.
        put(&mut s, BEGIN_NODE);
        for w in [*b"rese", *b"rved", *b"-mem", *b"ory\0"] {
            put(&mut s, u32::from_be_bytes(w));
        }
        for w in [
            PROP,
            4,
            0,
            2,
            PROP,
            4,
            15,
            2,
            BEGIN_NODE,
            u32::from_be_bytes(*b"a@0\0"),
        ] {
            put(&mut s, w);
        }
        for w in [PROP, 16, 27, 0, 0x4900_0000, 0, 0x2000, END_NODE, END_NODE] {
            put(&mut s, w);
        }
        put(&mut s, END_NODE);
        put(&mut s, END);
        let header = 40;
        let rsv = header;
        let structure = rsv + 32;
        let strs = structure + n;
        let total = strs + strings.len();
        let h = [
            MAGIC,
            u32::try_from(total).unwrap(),
            u32::try_from(structure).unwrap(),
            u32::try_from(strs).unwrap(),
            u32::try_from(rsv).unwrap(),
            17,
            16,
            0,
            u32::try_from(strings.len()).unwrap(),
            u32::try_from(n).unwrap(),
        ];
        for (i, w) in h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
        }
        out[rsv..rsv + 8].copy_from_slice(&0x4800_0000u64.to_be_bytes());
        out[rsv + 8..rsv + 16].copy_from_slice(&0x1000u64.to_be_bytes());
        out[structure..structure + n].copy_from_slice(&s[..n]);
        out[strs..total].copy_from_slice(strings);
        total
    }

    #[test]
    fn memory_and_reservations_are_read() {
        let mut blob = [0u8; 2048];
        let n = tree(
            &mut blob,
            &[(0x4000_0000, 0x4000_0000), (0x1_0000_0000, 0x2000_0000)],
            2,
        );
        let t = read(&blob[..n]).unwrap();
        assert_eq!(t.size, u64::try_from(n).unwrap());
        let m: [(u64, u64); 2] = [
            t.memory.iter().next().unwrap(),
            t.memory.iter().nth(1).unwrap(),
        ];
        assert_eq!(
            m,
            [(0x4000_0000, 0x4000_0000), (0x1_0000_0000, 0x2000_0000)]
        );
        assert_eq!(t.memory.iter().count(), 2);
        assert_eq!(t.reserved.iter().next(), Some((0x4800_0000, 0x1000)));
        assert_eq!(t.reserved.iter().nth(1), Some((0x4900_0000, 0x2000)));
        assert_eq!(t.reserved.iter().count(), 2);
        assert_eq!(t.smc, Some(true));
        assert_eq!(t.file, Some((0x7000_0000, 0x1234)));
        let cpus: [Cpu; 2] = [t.cpus.iter().next().unwrap(), t.cpus.iter().nth(1).unwrap()];
        assert_eq!(
            cpus,
            [
                Cpu {
                    mpidr: 0,
                    psci: true
                },
                Cpu {
                    mpidr: 0x101,
                    psci: true
                }
            ],
            "the third is not there"
        );
        assert_eq!(t.cpus.iter().count(), 2);
        assert_eq!(t.seed.1, 5);
        assert_eq!(t.seed.0[..5], [1, 2, 3, 4, 5]);
        let (at, length) = t.seed_at;
        assert_eq!(length, 5);
        let at = usize::try_from(at).unwrap();
        assert_eq!(blob[at..at + 5], [1, 2, 3, 4, 5]);
    }

    #[test]
    fn memory_over_the_same_bytes_twice_is_refused() {
        let mut blob = [0u8; 2048];
        let n = tree(
            &mut blob,
            &[(0x4000_0000, 0x4000_0000), (0x7000_0000, 0x1000)],
            2,
        );
        assert_eq!(read(&blob[..n]), Err(Wrong::Shape));
    }

    #[test]
    fn a_wipe_clears_those_bytes_alone() {
        let mut bytes = [0xffu8; 32];
        for (at, keep) in wipe(5, 13) {
            let at = usize::try_from(at).unwrap();
            let word = u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap()) & keep;
            bytes[at..at + 8].copy_from_slice(&word.to_le_bytes());
        }
        for (n, b) in bytes.iter().enumerate() {
            assert_eq!(*b == 0, (5..18).contains(&n), "byte {n}");
        }
        assert!(wipe(8, 8).eq([(8, 0)]));
        assert_eq!(wipe(0, 0).count(), 0);
    }

    #[test]
    fn one_address_cell_is_read_too() {
        let mut blob = [0u8; 2048];
        let n = tree(&mut blob, &[(0x4000_0000, 0x1000_0000)], 1);
        let t = read(&blob[..n]).unwrap();
        assert_eq!(t.memory.iter().next(), Some((0x4000_0000, 0x1000_0000)));
    }

    #[test]
    fn a_broken_tree_is_refused_whole() {
        let mut blob = [0u8; 2048];
        let n = tree(&mut blob, &[(0x4000_0000, 0x4000_0000)], 2);
        assert_eq!(read(&blob[..n - 8]), Err(Wrong::Shape));
        let mut bad = blob;
        bad[0] = 0;
        assert_eq!(read(&bad[..n]), Err(Wrong::Magic));
        // Every truncation is refused or read; none panics.
        for cut in 0..n {
            let _ = read(&blob[..cut]);
        }
        // Every one-byte change likewise.
        for i in 0..n {
            let mut b = blob;
            b[i] ^= 0xff;
            let _ = read(&b[..n]);
        }
    }
}
