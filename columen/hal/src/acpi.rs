//! The firmware's tables (ACPI), read at boot: which processors there
//! are (MADT), where PCI configuration space is (MCFG), and where the
//! IOMMUs are and what the firmware asks of them (IVRS).
//!
//! The tables are in memory the firmware wrote. The firmware is
//! trusted to boot the machine and not to be right: tables on real
//! machines are wrong in every way a table can be. So a table is read
//! through [`Bytes`] and never by a pointer, a length is checked
//! against a bound before anything is read by it, every table's
//! checksum is verified, and a table that asks for more than the
//! kernel has room for is an error and not a truncation: a processor
//! or an IOMMU the kernel does not know of is one it does not control.
//!
//! Layouts: ACPI specification 6.5, §5.2.5 (RSDP), §5.2.6 (header),
//! §5.2.8 (XSDT), §5.2.12 (MADT); PCI Firmware specification 3.3 §4.1.2
//! (MCFG); AMD I/O Virtualization Technology specification 48882
//! rev 3.10, §5.2 (IVRS).

/// Memory the firmware wrote, by physical address.
pub trait Bytes {
    /// Fill `into` with the bytes at `at`.
    ///
    /// # Errors
    /// [`Error::NotMemory`] if any of them is not memory that may be
    /// read.
    fn read(&self, at: u64, into: &mut [u8]) -> Result<(), Error>;
}

/// Why the tables could not be used. Each stops the boot: the kernel
/// does not run on a machine it cannot describe.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// An address in a table is not memory that may be read.
    NotMemory(u64),
    /// The root pointer is not one: wrong signature, an old revision
    /// with no 64-bit table, or a wrong checksum.
    BadRoot,
    /// A table's length is less than its header or more than
    /// [`MAX_TABLE`], or its checksum is wrong. The signature is
    /// given.
    BadTable([u8; 4]),
    /// An entry in a table is shorter than its kind, or runs past the
    /// end of the table.
    BadEntry([u8; 4]),
    /// A table lists more than the kernel has room for.
    TooMany([u8; 4]),
    /// A table the kernel needs is not there.
    Missing([u8; 4]),
    /// A PCI function is there that no IOMMU is said to stand before:
    /// its segment, and its bus, device and function in one number.
    /// Whatever it writes to memory, nothing checks.
    Uncovered(u16, u16),
    /// A PCI function says it is an IOMMU and the firmware's table
    /// does not list it: switched off or hidden, and with it whatever
    /// it should stand before.
    HiddenIommu(u16, u16),
}

/// No table the kernel reads is longer: a megabyte is more than a MADT
/// of 4096 processors or an IVRS with an entry for every device.
pub const MAX_TABLE: u32 = 1 << 20;
/// How many tables the root table may list.
pub const MAX_TABLES: u32 = 256;

const HEADER: u32 = 36;

fn bytes<const N: usize>(mem: &impl Bytes, at: u64) -> Result<[u8; N], Error> {
    let mut b = [0u8; N];
    mem.read(at, &mut b)?;
    Ok(b)
}

fn u16_at(mem: &impl Bytes, at: u64) -> Result<u16, Error> {
    Ok(u16::from_le_bytes(bytes(mem, at)?))
}

fn u32_at(mem: &impl Bytes, at: u64) -> Result<u32, Error> {
    Ok(u32::from_le_bytes(bytes(mem, at)?))
}

fn u64_at(mem: &impl Bytes, at: u64) -> Result<u64, Error> {
    Ok(u64::from_le_bytes(bytes(mem, at)?))
}

/// Whether the `len` bytes at `at` add up to zero, as every ACPI
/// structure's must.
fn sums_to_zero(mem: &impl Bytes, at: u64, len: u32) -> Result<bool, Error> {
    let mut sum = 0u8;
    let mut done = 0u32;
    while done < len {
        let mut chunk = [0u8; 64];
        let left = len.saturating_sub(done);
        let n = usize::try_from(left).map_or(chunk.len(), |l| l.min(chunk.len()));
        let part = chunk.get_mut(..n).ok_or(Error::NotMemory(at))?;
        let from = at
            .checked_add(u64::from(done))
            .ok_or(Error::NotMemory(at))?;
        mem.read(from, part)?;
        for b in part.iter() {
            sum = sum.wrapping_add(*b);
        }
        done = done.saturating_add(u32::try_from(n).map_err(|_| Error::NotMemory(at))?);
    }
    Ok(sum == 0)
}

/// A table whose header and checksum were verified.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Table {
    /// Where it is.
    pub at: u64,
    /// Its length, header included: at least the header, at most
    /// [`MAX_TABLE`].
    pub len: u32,
    /// Its signature.
    pub signature: [u8; 4],
}

impl Table {
    /// The table at `at`, if its length is one a table has and its
    /// bytes add up.
    ///
    /// # Errors
    /// [`Error::BadTable`], [`Error::NotMemory`].
    pub fn at(mem: &impl Bytes, at: u64) -> Result<Table, Error> {
        let signature: [u8; 4] = bytes(mem, at)?;
        let len = u32_at(mem, at.checked_add(4).ok_or(Error::NotMemory(at))?)?;
        if !(HEADER..=MAX_TABLE).contains(&len) || !sums_to_zero(mem, at, len)? {
            return Err(Error::BadTable(signature));
        }
        Ok(Table { at, len, signature })
    }

    /// The address of the byte `offset` into the table, if `size`
    /// bytes from there are inside it.
    fn within(&self, offset: u32, size: u32) -> Result<u64, Error> {
        let bad = Error::BadEntry(self.signature);
        let end = offset.checked_add(size).ok_or(bad)?;
        if end > self.len {
            return Err(bad);
        }
        self.at.checked_add(u64::from(offset)).ok_or(bad)
    }

    /// The byte at `offset`, or nothing where the table ends before.
    pub(crate) fn byte(&self, mem: &impl Bytes, offset: u32) -> Result<Option<u8>, Error> {
        let Ok(at) = self.within(offset, 1) else {
            return Ok(None);
        };
        let [byte] = bytes(mem, at)?;
        Ok(Some(byte))
    }

    /// The four bytes at `offset`, likewise.
    pub(crate) fn word(&self, mem: &impl Bytes, offset: u32) -> Result<Option<u32>, Error> {
        let at = self.within(offset, 4).ok();
        at.map(|at| u32_at(mem, at)).transpose()
    }

    /// The address in the long form at `offset`, likewise: the space
    /// it is in, how many bits are there, and where.
    pub(crate) fn address(
        &self,
        mem: &impl Bytes,
        offset: u32,
    ) -> Result<Option<(u8, u8, u64)>, Error> {
        let Ok(at) = self.within(offset, 12) else {
            return Ok(None);
        };
        let [space, bits]: [u8; 2] = bytes(mem, at)?;
        let address = u64_at(mem, at.checked_add(4).ok_or(Error::NotMemory(at))?)?;
        Ok(Some((space, bits, address)))
    }
}

/// The root table (XSDT), found through the root pointer the loader
/// was given.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Root(Table);

impl Root {
    /// Follow the root pointer at `rsdp`.
    ///
    /// # Errors
    /// [`Error::BadRoot`] for a pointer of revision 1 (no 64-bit root
    /// table: no machine the kernel runs on has one), a wrong
    /// signature or checksum, or a root table that is not an XSDT;
    /// [`Error::BadTable`], [`Error::NotMemory`].
    pub fn find(mem: &impl Bytes, rsdp: u64) -> Result<Root, Error> {
        let b: [u8; 36] = bytes(mem, rsdp)?;
        let signature = b.get(..8).ok_or(Error::BadRoot)?;
        let revision = b.get(15).copied().ok_or(Error::BadRoot)?;
        let len = u32_at(mem, rsdp.checked_add(20).ok_or(Error::BadRoot)?)?;
        if signature != b"RSD PTR "
            || revision < 2
            || !(36..=4096).contains(&len)
            || !sums_to_zero(mem, rsdp, 20)?
            || !sums_to_zero(mem, rsdp, len)?
        {
            return Err(Error::BadRoot);
        }
        let xsdt = u64_at(mem, rsdp.checked_add(24).ok_or(Error::BadRoot)?)?;
        let table = Table::at(mem, xsdt)?;
        let entries = table.len.saturating_sub(HEADER);
        if &table.signature != b"XSDT" || entries % 8 != 0 {
            return Err(Error::BadRoot);
        }
        if entries / 8 > MAX_TABLES {
            return Err(Error::TooMany(table.signature));
        }
        Ok(Root(table))
    }

    /// The table with this signature, verified. `None` if the root
    /// lists none. A listed table of another signature that does not
    /// add up is not this call's concern: firmware lists tables the
    /// kernel has no use for.
    ///
    /// # Errors
    /// [`Error::NotMemory`] if any listed table cannot be read at
    /// all: the one asked for may be it. [`Error::TooMany`] if two
    /// tables have the signature: one of them is not the truth, and
    /// nothing says which (review finding C-H1-3).
    /// [`Error::BadTable`].
    pub fn table(&self, mem: &impl Bytes, signature: &[u8; 4]) -> Result<Option<Table>, Error> {
        let count = self.0.len.saturating_sub(HEADER) / 8;
        let mut found = None;
        for i in 0..count {
            let offset = i.saturating_mul(8).saturating_add(HEADER);
            let at = u64_at(mem, self.0.within(offset, 8)?)?;
            let listed: [u8; 4] = bytes(mem, at)?;
            if &listed == signature {
                if found.is_some() {
                    return Err(Error::TooMany(*signature));
                }
                found = Some(Table::at(mem, at)?);
            }
        }
        Ok(found)
    }

    /// As [`Root::table`], for a table the kernel cannot do without.
    ///
    /// # Errors
    /// [`Error::Missing`], and as [`Root::table`].
    pub fn needed(&self, mem: &impl Bytes, signature: &[u8; 4]) -> Result<Table, Error> {
        self.table(mem, signature)?
            .ok_or(Error::Missing(*signature))
    }
}

/// The power management timer, a counter that runs at
/// [`crate::time::PM_HZ`] whatever the processor does: what the rate
/// of the processor's own time counter is measured against where the
/// processor does not say it (hardware layer design §5c, H4-6).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PowerTimer {
    /// The I/O port its four bytes are read at.
    pub port: u16,
    /// Whether it counts with 32 bits; 24 otherwise.
    pub wide: bool,
}

impl PowerTimer {
    /// The timer a fixed description table (`FACP`) names, if it
    /// names one that is read by port. None where the firmware says
    /// the machine has no such hardware, names no timer, or names one
    /// in memory or anywhere else that is not port space: that one is
    /// not read in this step (review finding C-H4-2).
    ///
    /// # Errors
    /// [`Error::BadEntry`] for a table too short to say, [`Error::NotMemory`].
    pub fn read(mem: &impl Bytes, t: &Table) -> Result<Option<PowerTimer>, Error> {
        const REDUCED: u32 = 1 << 20;
        const WIDE: u32 = 1 << 8;
        const PORTS: u8 = 1;
        let flags = u32_at(mem, t.within(112, 4)?)?;
        if flags & REDUCED != 0 {
            return Ok(None);
        }
        let wide = flags & WIDE != 0;
        let port = |address: u64| {
            // Four bytes of ports, all of them ports.
            u16::try_from(address)
                .ok()
                .filter(|p| *p != 0 && *p <= u16::MAX.saturating_sub(3))
                .map(|port| PowerTimer { port, wide })
        };
        // The longer form wins where the table has it and it says
        // anything, as the specification has it.
        if let Ok(at) = t.within(208, 12) {
            let [space]: [u8; 1] = bytes(mem, at)?;
            let address = u64_at(mem, at.checked_add(4).ok_or(Error::NotMemory(at))?)?;
            if address != 0 {
                return Ok(if space == PORTS { port(address) } else { None });
            }
        }
        let [length]: [u8; 1] = bytes(mem, t.within(91, 1)?)?;
        let block = u32_at(mem, t.within(76, 4)?)?;
        Ok(if length == 4 {
            port(u64::from(block))
        } else {
            None
        })
    }
}

/// How many processors the kernel has room for: a core's bit in a word
/// of the record (`columen-core`).
pub const MAX_PROCESSORS: usize = 63;
/// How many I/O interrupt controllers.
pub const MAX_IO_APICS: usize = 8;
/// How many legacy interrupts the firmware may move.
pub const MAX_OVERRIDES: usize = 16;

/// An I/O interrupt controller.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct IoApic {
    /// Its identifier.
    pub id: u8,
    /// Where its registers are.
    pub address: u32,
    /// The first global interrupt it takes.
    pub first: u32,
}

/// A legacy interrupt that arrives as another global interrupt.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Override {
    /// The legacy interrupt line (0 to 15).
    pub source: u8,
    /// The global interrupt it arrives as.
    pub global: u32,
    /// Polarity and trigger, as the table has them.
    pub flags: u16,
}

/// What the MADT says: the processors that can be started and the
/// interrupt controllers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Processors {
    ids: [u32; MAX_PROCESSORS],
    count: usize,
    io_apics: [IoApic; MAX_IO_APICS],
    io_apic_count: usize,
    overrides: [Override; MAX_OVERRIDES],
    override_count: usize,
    passed_over: u32,
}

impl Processors {
    /// How many entries were passed over because their number is the
    /// one that means every processor (quirks register, Q-31b).
    #[must_use]
    pub fn passed_over(&self) -> u32 {
        self.passed_over
    }

    /// The interrupt controller identifier (x2APIC) of each processor
    /// that is on or can be turned on, in the table's order.
    #[must_use]
    pub fn ids(&self) -> &[u32] {
        self.ids.get(..self.count).unwrap_or(&[])
    }

    /// The I/O interrupt controllers.
    #[must_use]
    pub fn io_apics(&self) -> &[IoApic] {
        self.io_apics.get(..self.io_apic_count).unwrap_or(&[])
    }

    /// The legacy interrupts that were moved.
    #[must_use]
    pub fn overrides(&self) -> &[Override] {
        self.overrides.get(..self.override_count).unwrap_or(&[])
    }

    /// Read the MADT.
    ///
    /// A processor is listed once: firmware that gives one both as a
    /// local APIC and as a local x2APIC entry is common, and two
    /// entries with one identifier would have the kernel start one
    /// processor twice.
    ///
    /// # Errors
    /// [`Error::BadEntry`] for an entry shorter than its kind or past
    /// the end; [`Error::TooMany`] for more processors, controllers or
    /// moved interrupts than there is room for: a processor left out
    /// would run without the kernel; [`Error::Missing`] if no
    /// processor is listed at all.
    pub fn read(mem: &impl Bytes, t: &Table) -> Result<Processors, Error> {
        let sig = t.signature;
        let mut p = Processors {
            ids: [0; MAX_PROCESSORS],
            count: 0,
            io_apics: [IoApic::default(); MAX_IO_APICS],
            io_apic_count: 0,
            overrides: [Override::default(); MAX_OVERRIDES],
            override_count: 0,
            passed_over: 0,
        };
        // Enabled, or can be enabled later (bits 0 and 1 of the flags).
        let usable = |flags: u32| flags & 3 != 0;
        let mut offset = HEADER.saturating_add(8);
        while offset < t.len {
            let head: [u8; 2] = bytes(mem, t.within(offset, 2)?)?;
            let [kind, len] = head;
            let len = u32::from(len);
            if len < 2 {
                return Err(Error::BadEntry(sig));
            }
            let at = t.within(offset, len)?;
            let field = |o: u64| at.checked_add(o).ok_or(Error::BadEntry(sig));
            let id = match (kind, len) {
                (0, 8..) => {
                    let b: [u8; 2] = bytes(mem, field(2)?)?;
                    let [_, apic] = b;
                    // In an entry of this kind the number means
                    // every processor: a place kept free by the
                    // firmware, whatever its flags say.
                    if apic == u8::MAX {
                        p.passed_over = p.passed_over.saturating_add(1);
                        None
                    } else {
                        usable(u32_at(mem, field(4)?)?).then_some(u32::from(apic))
                    }
                }
                (9, 16..) => {
                    let id = u32_at(mem, field(4)?)?;
                    // A command to this number goes to every
                    // processor, the sender too.
                    if id == u32::MAX {
                        p.passed_over = p.passed_over.saturating_add(1);
                        None
                    } else {
                        usable(u32_at(mem, field(8)?)?).then_some(id)
                    }
                }
                (1, 12..) => {
                    let b: [u8; 1] = bytes(mem, field(2)?)?;
                    let slot = p
                        .io_apics
                        .get_mut(p.io_apic_count)
                        .ok_or(Error::TooMany(sig))?;
                    *slot = IoApic {
                        id: u8::from_le_bytes(b),
                        address: u32_at(mem, field(4)?)?,
                        first: u32_at(mem, field(8)?)?,
                    };
                    p.io_apic_count = p.io_apic_count.saturating_add(1);
                    None
                }
                (2, 10..) => {
                    let b: [u8; 1] = bytes(mem, field(3)?)?;
                    let slot = p
                        .overrides
                        .get_mut(p.override_count)
                        .ok_or(Error::TooMany(sig))?;
                    *slot = Override {
                        source: u8::from_le_bytes(b),
                        global: u32_at(mem, field(4)?)?,
                        flags: u16_at(mem, field(8)?)?,
                    };
                    p.override_count = p.override_count.saturating_add(1);
                    None
                }
                // A kind the kernel reads, too short to be one.
                (0 | 1 | 2 | 9, _) => return Err(Error::BadEntry(sig)),
                // Other kinds (NMI sources, address override, other
                // architectures) are skipped by their length.
                _ => None,
            };
            if let Some(id) = id {
                let listed = p.ids.get(..p.count).unwrap_or(&[]).contains(&id);
                if !listed {
                    *p.ids.get_mut(p.count).ok_or(Error::TooMany(sig))? = id;
                    p.count = p.count.saturating_add(1);
                }
            }
            offset = offset.saturating_add(len);
        }
        if p.count == 0 {
            return Err(Error::Missing(sig));
        }
        Ok(p)
    }
}

/// How many ranges of PCI configuration space.
pub const MAX_SEGMENTS: usize = 8;

/// One range of memory-mapped PCI configuration space.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct ConfigSpace {
    /// Where the configuration space of bus 0 of the segment would be:
    /// bus `b` begins `b << 20` bytes on.
    pub base: u64,
    /// The PCI segment.
    pub segment: u16,
    /// The first bus it covers.
    pub first_bus: u8,
    /// The last bus it covers.
    pub last_bus: u8,
}

impl ConfigSpace {
    /// Where the 4 KiB of configuration space of a function are.
    /// `None` for a bus outside the range, a device above 31, a
    /// function above 7, or an address past the end of all addresses.
    #[must_use]
    pub fn function(&self, bus: u8, device: u8, function: u8) -> Option<u64> {
        if !(self.first_bus..=self.last_bus).contains(&bus) || device > 31 || function > 7 {
            return None;
        }
        let offset =
            (u64::from(bus) << 20) | (u64::from(device) << 15) | (u64::from(function) << 12);
        self.base.checked_add(offset)
    }
}

/// What the MCFG says.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ConfigSpaces {
    ranges: [ConfigSpace; MAX_SEGMENTS],
    count: usize,
}

impl ConfigSpaces {
    /// The ranges.
    #[must_use]
    pub fn ranges(&self) -> &[ConfigSpace] {
        self.ranges.get(..self.count).unwrap_or(&[])
    }

    /// Read the MCFG.
    ///
    /// # Errors
    /// [`Error::BadEntry`] for a table that is not a whole number of
    /// entries, a range whose buses are in the wrong order, whose base
    /// is not a megabyte's multiple, or that runs past the end of all
    /// addresses, and for two ranges that cover the same bus of one
    /// segment; [`Error::TooMany`].
    pub fn read(mem: &impl Bytes, t: &Table) -> Result<ConfigSpaces, Error> {
        let sig = t.signature;
        let bad = Error::BadEntry(sig);
        let first = HEADER.saturating_add(8);
        let body = t.len.checked_sub(first).ok_or(bad)?;
        if body % 16 != 0 {
            return Err(bad);
        }
        let mut c = ConfigSpaces {
            ranges: [ConfigSpace::default(); MAX_SEGMENTS],
            count: 0,
        };
        for i in 0..body / 16 {
            let at = t.within(i.saturating_mul(16).saturating_add(first), 16)?;
            let field = |o: u64| at.checked_add(o).ok_or(bad);
            let buses: [u8; 2] = bytes(mem, field(10)?)?;
            let [first_bus, last_bus] = buses;
            let range = ConfigSpace {
                base: u64_at(mem, at)?,
                segment: u16_at(mem, field(8)?)?,
                first_bus,
                last_bus,
            };
            let end = (u64::from(last_bus) << 20)
                .checked_add(1 << 20)
                .and_then(|bytes| range.base.checked_add(bytes));
            if first_bus > last_bus || range.base & 0xf_ffff != 0 || end.is_none() {
                return Err(bad);
            }
            let overlaps = c.ranges().iter().any(|o| {
                o.segment == range.segment
                    && o.first_bus <= range.last_bus
                    && range.first_bus <= o.last_bus
            });
            if overlaps {
                return Err(bad);
            }
            *c.ranges.get_mut(c.count).ok_or(Error::TooMany(sig))? = range;
            c.count = c.count.saturating_add(1);
        }
        Ok(c)
    }
}

/// How many IOMMUs.
pub const MAX_IOMMUS: usize = 8;
/// How many ranges the firmware may ask to be left as they are.
pub const MAX_ASKED: usize = 16;
/// How many ranges of devices the IOMMUs may be said to stand before.
pub const MAX_COVERED: usize = 128;
/// How many ranges of devices may be said to speak under another
/// device's number.
pub const MAX_ALIASES: usize = 32;

/// A range of PCI functions an IOMMU stands before (from the device
/// entries of an IVHD block).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Covered {
    /// The PCI segment.
    pub segment: u16,
    /// The first function, as bus, device and function in one number.
    pub first: u16,
    /// The last.
    pub last: u16,
}

/// A range of PCI functions whose requests reach the IOMMU under
/// another function's number (a bridge's, mostly). Needed the day one
/// of them is given a translation: the entry that counts is the
/// alias's.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Alias {
    /// Which functions.
    pub of: Covered,
    /// The number they speak under.
    pub alias: u16,
}

/// One IOMMU (AMD-Vi), as an IVHD block describes it.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Iommu {
    /// Where its registers are.
    pub base: u64,
    /// The PCI segment it serves.
    pub segment: u16,
    /// Its own PCI function, as bus, device and function in one
    /// number: the function whose configuration space the root task
    /// never gets (hardware layer design §9, review finding C-H-4).
    pub function: u16,
    /// Where in that function's configuration space its capability
    /// block is.
    pub capability: u16,
    /// The kind of block the description came from (0x10, 0x11 or
    /// 0x40); the newest kind the firmware gave for this IOMMU.
    pub kind: u8,
}

/// A range of memory the firmware asks the IOMMU to treat specially
/// for some device (an IVMD block): mapped one to one, or left out of
/// translation. The kernel grants neither (kernel spec §3.7); the
/// hardware layer refuses the device or the boot, and needs the list
/// to say which.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Asked {
    /// 0x20 for every device, 0x21 for one, 0x22 for a range of them.
    pub kind: u8,
    /// The block's flags: unity mapping, readable, writable, exclusion.
    pub flags: u8,
    /// The device, or the first of the range.
    pub device: u16,
    /// The last device of a range; otherwise as the table has it.
    pub last: u16,
    /// Where the memory begins.
    pub start: u64,
    /// How long it is.
    pub length: u64,
}

impl Asked {
    /// Whether the block is about the function of this number: every
    /// block for all devices, one for that device, a range with it.
    /// A kind that is none of the three names every function: what
    /// is not understood is not given out.
    #[must_use]
    pub fn names(&self, number: u16) -> bool {
        match self.kind {
            0x21 => self.device == number,
            0x22 => (self.device..=self.last).contains(&number),
            _ => true,
        }
    }
}

/// What the IVRS says.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Iommus {
    guarded: bool,
    units: [Iommu; MAX_IOMMUS],
    count: usize,
    asked: [Asked; MAX_ASKED],
    asked_count: usize,
    covered: [Covered; MAX_COVERED],
    covered_count: usize,
    aliases: [Alias; MAX_ALIASES],
    alias_count: usize,
}

impl Iommus {
    /// Whether the firmware says that it had the IOMMUs keep devices
    /// from memory before the boot (`IVinfo`, bit 1). Until the
    /// kernel's own are on, everything rests on that (hal spec H5-2).
    #[must_use]
    pub const fn guarded(&self) -> bool {
        self.guarded
    }

    /// The ranges of functions some IOMMU stands before.
    #[must_use]
    pub fn covered(&self) -> &[Covered] {
        self.covered.get(..self.covered_count).unwrap_or(&[])
    }

    /// The functions that speak under another's number.
    #[must_use]
    pub fn aliases(&self) -> &[Alias] {
        self.aliases.get(..self.alias_count).unwrap_or(&[])
    }

    /// Whether an IOMMU stands before this function.
    #[must_use]
    pub fn covers(&self, segment: u16, function: u16) -> bool {
        self.covered()
            .iter()
            .any(|c| c.segment == segment && (c.first..=c.last).contains(&function))
    }

    fn cover(&mut self, range: Covered, alias: Option<u16>, sig: [u8; 4]) -> Result<(), Error> {
        if !self.covered().contains(&range) {
            let n = self.covered_count;
            *self.covered.get_mut(n).ok_or(Error::TooMany(sig))? = range;
            self.covered_count = n.saturating_add(1);
        }
        if let Some(alias) = alias {
            let alias = Alias { of: range, alias };
            if !self.aliases().contains(&alias) {
                let n = self.alias_count;
                *self.aliases.get_mut(n).ok_or(Error::TooMany(sig))? = alias;
                self.alias_count = n.saturating_add(1);
            }
        }
        Ok(())
    }

    /// Read the device entries of one IVHD block: `from..to` are
    /// offsets into the table.
    fn devices(
        &mut self,
        mem: &impl Bytes,
        t: &Table,
        segment: u16,
        from: u32,
        to: u32,
    ) -> Result<(), Error> {
        let sig = t.signature;
        let bad = Error::BadEntry(sig);
        // A range that has begun: its first function and its alias.
        let mut open: Option<(u16, Option<u16>)> = None;
        let mut offset = from;
        while offset < to {
            let kind: [u8; 1] = bytes(mem, t.within(offset, 1)?)?;
            let [kind] = kind;
            // The size of an entry is in the two highest bits of its
            // kind, but for the one kind that says its own.
            let len = match kind {
                0xf0 => {
                    let extra: [u8; 1] = bytes(mem, t.within(offset.saturating_add(21), 1)?)?;
                    22u32.saturating_add(u32::from(extra[0]))
                }
                0x00..=0x3f => 4,
                0x40..=0x7f => 8,
                0x80..=0xbf => 16,
                0xc0..=0xff => 32,
            };
            let end = offset.checked_add(len).ok_or(bad)?;
            if end > to {
                return Err(bad);
            }
            let at = t.within(offset, len)?;
            let device = u16_at(mem, at.checked_add(1).ok_or(bad)?)?;
            let second = |mem| u16_at(mem, at.checked_add(5).ok_or(bad)?);
            let one = |first, last| Covered {
                segment,
                first,
                last,
            };
            match kind {
                // Every function of the segment.
                0x01 => self.cover(one(0, u16::MAX), None, sig)?,
                0x02 | 0x46 => self.cover(one(device, device), None, sig)?,
                0x42 => self.cover(one(device, device), Some(second(mem)?), sig)?,
                0x03 | 0x47 | 0x43 => {
                    if open.is_some() {
                        return Err(bad);
                    }
                    let alias = if kind == 0x43 {
                        Some(second(mem)?)
                    } else {
                        None
                    };
                    open = Some((device, alias));
                }
                0x04 => {
                    let (first, alias) = open.take().ok_or(bad)?;
                    if device < first {
                        return Err(bad);
                    }
                    self.cover(one(first, device), alias, sig)?;
                }
                // An interrupt controller or a timer that is no PCI
                // function of its own: its number is where a function
                // has its alias.
                0x48 => {
                    let device = second(mem)?;
                    self.cover(one(device, device), None, sig)?;
                }
                // Padding, and kinds this kernel has no use for. One
                // of those can only have said that more is covered:
                // passing it over believes less, never more.
                _ => {}
            }
            offset = end;
        }
        if open.is_some() {
            return Err(bad);
        }
        Ok(())
    }

    /// The IOMMUs.
    #[must_use]
    pub fn units(&self) -> &[Iommu] {
        self.units.get(..self.count).unwrap_or(&[])
    }

    /// What the firmware asks to be mapped one to one or left out.
    #[must_use]
    pub fn asked(&self) -> &[Asked] {
        self.asked.get(..self.asked_count).unwrap_or(&[])
    }

    /// Read the IVRS.
    ///
    /// Firmware describes one IOMMU in up to three blocks of
    /// different kinds, for systems of different ages. They are one
    /// IOMMU if they name the same function of the same segment, and
    /// must then give the same registers.
    ///
    /// # Errors
    /// [`Error::BadEntry`] for a block shorter than its kind, past the
    /// end of the table, of a kind the specification does not have,
    /// with registers that are not on a page boundary, or for two
    /// descriptions of one IOMMU that differ; [`Error::TooMany`];
    /// [`Error::Missing`] if the table describes no IOMMU.
    pub fn read(mem: &impl Bytes, t: &Table) -> Result<Iommus, Error> {
        let sig = t.signature;
        let bad = Error::BadEntry(sig);
        let info = u32_at(mem, t.within(HEADER, 4)?)?;
        let mut v = Iommus {
            guarded: info & 1 << 1 != 0,
            units: [Iommu::default(); MAX_IOMMUS],
            count: 0,
            asked: [Asked::default(); MAX_ASKED],
            asked_count: 0,
            covered: [Covered::default(); MAX_COVERED],
            covered_count: 0,
            aliases: [Alias::default(); MAX_ALIASES],
            alias_count: 0,
        };
        let mut offset = HEADER.saturating_add(12);
        while offset < t.len {
            let head: [u8; 2] = bytes(mem, t.within(offset, 4)?)?;
            let [kind, flags] = head;
            let len = u32::from(u16_at(mem, t.within(offset.saturating_add(2), 2)?)?);
            let least = match kind {
                0x10 => 24,
                0x11 | 0x40 => 40,
                0x20..=0x22 => 32,
                _ => return Err(bad),
            };
            if len < least {
                return Err(bad);
            }
            let at = t.within(offset, len)?;
            let field = |o: u64| at.checked_add(o).ok_or(bad);
            if matches!(kind, 0x20..=0x22) {
                let slot = v.asked.get_mut(v.asked_count).ok_or(Error::TooMany(sig))?;
                *slot = Asked {
                    kind,
                    flags,
                    device: u16_at(mem, field(4)?)?,
                    last: u16_at(mem, field(6)?)?,
                    start: u64_at(mem, field(16)?)?,
                    length: u64_at(mem, field(24)?)?,
                };
                v.asked_count = v.asked_count.saturating_add(1);
            } else {
                let unit = Iommu {
                    function: u16_at(mem, field(4)?)?,
                    capability: u16_at(mem, field(6)?)?,
                    base: u64_at(mem, field(8)?)?,
                    segment: u16_at(mem, field(16)?)?,
                    kind,
                };
                if unit.base == 0 || unit.base & 0xfff != 0 {
                    return Err(bad);
                }
                let same = |o: &Iommu| (o.segment, o.function) == (unit.segment, unit.function);
                let count = v.count;
                match v
                    .units
                    .get_mut(..count)
                    .and_then(|u| u.iter_mut().find(|o| same(o)))
                {
                    Some(known) => {
                        if (known.base, known.capability) != (unit.base, unit.capability) {
                            return Err(bad);
                        }
                        known.kind = known.kind.max(kind);
                    }
                    None => {
                        // Two IOMMUs do not share registers.
                        if v.units().iter().any(|o| o.base == unit.base) {
                            return Err(bad);
                        }
                        *v.units.get_mut(count).ok_or(Error::TooMany(sig))? = unit;
                        v.count = count.saturating_add(1);
                    }
                }
                let end = offset.checked_add(len).ok_or(bad)?;
                v.devices(mem, t, unit.segment, offset.saturating_add(least), end)?;
            }
            offset = offset.saturating_add(len);
        }
        if v.count == 0 {
            return Err(Error::Missing(sig));
        }
        Ok(v)
    }
}

/// Look at every PCI function there is and refuse the machine if any
/// could write to memory unchecked (review finding C-H1-2). Blocking
/// every device at its IOMMU does nothing for a function no IOMMU
/// stands before, or for one behind an IOMMU the firmware has
/// switched off and left out of its table.
///
/// `config` reads configuration space where the MCFG says it is. Only
/// reads are made. A function that is not there reads as all ones.
///
/// # Errors
/// [`Error::Uncovered`], [`Error::HiddenIommu`], [`Error::NotMemory`].
pub fn every_function_is_behind_an_iommu(
    config: &impl Bytes,
    spaces: &ConfigSpaces,
    iommus: &Iommus,
) -> Result<(), Error> {
    for space in spaces.ranges() {
        for bus in space.first_bus..=space.last_bus {
            for device in 0..32u8 {
                for function in 0..8u8 {
                    let Some(at) = space.function(bus, device, function) else {
                        continue;
                    };
                    let field = |o: u64| at.checked_add(o).ok_or(Error::NotMemory(at));
                    if u16_at(config, at)? == 0xffff {
                        // No first function, no device.
                        if function == 0 {
                            break;
                        }
                        continue;
                    }
                    let number =
                        (u16::from(bus) << 8) | (u16::from(device) << 3) | u16::from(function);
                    let listed = iommus
                        .units()
                        .iter()
                        .any(|u| (u.segment, u.function) == (space.segment, number));
                    // Class 08, subclass 06: an IOMMU.
                    let class: [u8; 2] = bytes(config, field(0x0a)?)?;
                    if class == [0x06, 0x08] && !listed {
                        return Err(Error::HiddenIommu(space.segment, number));
                    }
                    // An IOMMU does not stand before itself, and
                    // writes to no memory but its own logs.
                    if !listed && !iommus.covers(space.segment, number) {
                        return Err(Error::Uncovered(space.segment, number));
                    }
                    // A device with one function answers for the
                    // others with the first one's registers or not at
                    // all: its header says whether there are more.
                    let kind: [u8; 1] = bytes(config, field(0x0e)?)?;
                    if function == 0 && kind[0] & 0x80 == 0 {
                        break;
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::panic
)]
pub(crate) mod tests {
    extern crate std;
    use super::*;
    use std::vec;
    use std::vec::Vec;

    /// Configuration space of segment 0 for these buses.
    pub(crate) fn one_space(base: u64, first_bus: u8, last_bus: u8) -> ConfigSpaces {
        let mut ranges = [ConfigSpace {
            base: 0,
            segment: 0,
            first_bus: 0,
            last_bus: 0,
        }; MAX_SEGMENTS];
        if let Some(first) = ranges.first_mut() {
            *first = ConfigSpace {
                base,
                segment: 0,
                first_bus,
                last_bus,
            };
        }
        ConfigSpaces { ranges, count: 1 }
    }

    /// One IOMMU whose own function is this one, standing before
    /// every function of its segment.
    pub(crate) fn iommus_with_unit(segment: u16, function: u16) -> Iommus {
        let mut units = [Iommu::default(); MAX_IOMMUS];
        if let Some(first) = units.first_mut() {
            first.segment = segment;
            first.function = function;
        }
        let mut covered = [Covered::default(); MAX_COVERED];
        if let Some(first) = covered.first_mut() {
            *first = Covered {
                segment,
                first: 0,
                last: u16::MAX,
            };
        }
        Iommus {
            guarded: false,
            units,
            count: 1,
            asked: [Asked::default(); MAX_ASKED],
            asked_count: 0,
            covered,
            covered_count: 1,
            aliases: [Alias::default(); MAX_ALIASES],
            alias_count: 0,
        }
    }

    /// The same, with its registers at `base`.
    pub(crate) fn iommus_with_unit_at(base: u64, segment: u16, function: u16) -> Iommus {
        let mut all = iommus_with_unit(segment, function);
        if let Some(first) = all.units.first_mut() {
            first.base = base;
        }
        all
    }

    /// The same, with a range of functions that speak under another
    /// function's number.
    pub(crate) fn iommus_with_alias(
        segment: u16,
        function: u16,
        (first, last): (u16, u16),
        alias: u16,
    ) -> Iommus {
        let mut all = iommus_with_unit(segment, function);
        if let Some(place) = all.aliases.first_mut() {
            *place = Alias {
                of: Covered {
                    segment,
                    first,
                    last,
                },
                alias,
            };
            all.alias_count = 1;
        }
        all
    }

    /// The same, with blocks that ask for memory mapped as it is:
    /// the kind of each (0x20 for every device, 0x21 for one, 0x22
    /// for a range), the device and the last of a range.
    pub(crate) fn iommus_with_asked(
        segment: u16,
        function: u16,
        blocks: &[(u8, u16, u16)],
    ) -> Iommus {
        asking(iommus_with_unit(segment, function), blocks)
    }

    /// `all`, with such blocks.
    pub(crate) fn asking(mut all: Iommus, blocks: &[(u8, u16, u16)]) -> Iommus {
        for (place, (kind, device, last)) in all.asked.iter_mut().zip(blocks) {
            *place = Asked {
                kind: *kind,
                flags: 0x0d,
                device: *device,
                last: *last,
                start: 0x7000_0000,
                length: 0x1000,
            };
            all.asked_count += 1;
        }
        all
    }

    /// Memory that begins at an address and is as long as its bytes.
    struct Image {
        base: u64,
        bytes: Vec<u8>,
    }

    impl Bytes for Image {
        fn read(&self, at: u64, into: &mut [u8]) -> Result<(), Error> {
            let from = at.checked_sub(self.base).ok_or(Error::NotMemory(at))? as usize;
            let part = from
                .checked_add(into.len())
                .and_then(|end| self.bytes.get(from..end))
                .ok_or(Error::NotMemory(at))?;
            into.copy_from_slice(part);
            Ok(())
        }
    }

    fn sum(b: &[u8]) -> u8 {
        b.iter().fold(0u8, |a, x| a.wrapping_add(*x))
    }

    /// A table: header with its length and checksum, then the body.
    fn table(signature: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut t = vec![0u8; 36];
        t[..4].copy_from_slice(signature);
        t[4..8].copy_from_slice(&((36 + body.len()) as u32).to_le_bytes());
        t[8] = 4;
        t.extend_from_slice(body);
        t[9] = 0u8.wrapping_sub(sum(&t));
        t
    }

    const BASE: u64 = 0x7f00_0000;

    /// A fixed description table of `len` bytes with the timer's
    /// fields set.
    fn fixed(len: usize, block: u32, length: u8, flags: u32, long: Option<(u8, u64)>) -> Image {
        let mut body = vec![0u8; len - 36];
        body[76 - 36..80 - 36].copy_from_slice(&block.to_le_bytes());
        body[91 - 36] = length;
        if let Some(place) = body.get_mut(112 - 36..116 - 36) {
            place.copy_from_slice(&flags.to_le_bytes());
        }
        if let Some((space, address)) = long {
            body[208 - 36] = space;
            body[208 - 36 + 1] = 32;
            body[212 - 36..220 - 36].copy_from_slice(&address.to_le_bytes());
        }
        Image {
            base: BASE,
            bytes: table(b"FACP", &body),
        }
    }

    #[test]
    fn the_power_timer_is_taken_only_where_it_is_read_by_port() {
        let read = |image: &Image| {
            let t = Table::at(image, BASE).unwrap();
            PowerTimer::read(image, &t)
        };
        let timer = |port, wide| Ok(Some(PowerTimer { port, wide }));
        // The short table of the first version, 24 bits and 32.
        assert_eq!(read(&fixed(116, 0x608, 4, 0, None)), timer(0x608, false));
        assert_eq!(
            read(&fixed(116, 0x608, 4, 1 << 8, None)),
            timer(0x608, true)
        );
        // A long table whose long form says nothing: the short one.
        assert_eq!(read(&fixed(276, 0x608, 4, 0, None)), timer(0x608, false));
        assert_eq!(
            read(&fixed(276, 0x608, 4, 0, Some((0, 0)))),
            timer(0x608, false)
        );
        // The long form wins.
        assert_eq!(
            read(&fixed(276, 0x608, 4, 1 << 8, Some((1, 0xb008)))),
            timer(0xb008, true)
        );
        // In memory, in configuration space, in anything but ports:
        // not taken, and the short form is not fallen back on.
        for space in [0u8, 2, 3, 0x7f] {
            assert_eq!(
                read(&fixed(276, 0x608, 4, 0, Some((space, 0xfed0_0000)))),
                Ok(None),
                "{space}"
            );
        }
        // A small number in memory is still not a port.
        assert_eq!(read(&fixed(276, 0x608, 4, 0, Some((0, 0x608)))), Ok(None));
        // No timer: none named, another length, no such hardware, a
        // port that is none or has no room for four bytes.
        assert_eq!(read(&fixed(116, 0, 4, 0, None)), Ok(None));
        assert_eq!(read(&fixed(116, 0x608, 0, 0, None)), Ok(None));
        assert_eq!(read(&fixed(116, 0x608, 3, 0, None)), Ok(None));
        assert_eq!(
            read(&fixed(276, 0x608, 4, 1 << 20, Some((1, 0xb008)))),
            Ok(None)
        );
        assert_eq!(read(&fixed(116, 0x1_0608, 4, 0, None)), Ok(None));
        assert_eq!(read(&fixed(116, 0xfffd, 4, 0, None)), Ok(None));
        assert_eq!(read(&fixed(116, 0xfffc, 4, 0, None)), timer(0xfffc, false));
        assert_eq!(read(&fixed(276, 0, 0, 0, Some((1, 0x1_0000)))), Ok(None));
        // A table that ends before its flags cannot say.
        assert_eq!(
            read(&fixed(112, 0x608, 4, 0, None)),
            Err(Error::BadEntry(*b"FACP"))
        );
        // One that ends inside the long form has none.
        assert_eq!(read(&fixed(216, 0x608, 4, 0, None)), timer(0x608, false));
    }

    #[test]
    fn the_ports_the_fixed_table_names_are_kept() {
        use crate::x86_64::ports::Kept;
        use columen_abi::ports::Width;
        // One block at a time, in the short form and in the long.
        let read = |len: usize, put: &[(usize, &[u8])]| {
            let mut body = vec![0u8; len - 36];
            for (at, what) in put {
                body[at - 36..at - 36 + what.len()].copy_from_slice(what);
            }
            let image = Image {
                base: BASE,
                bytes: table(b"FACP", &body),
            };
            Kept::read(&image, &Table::at(&image, BASE).unwrap()).unwrap()
        };
        let long = |space: u8, bits: u8, port: u64| {
            let mut g = vec![space, bits, 0, 0];
            g.extend_from_slice(&port.to_le_bytes());
            g
        };
        let kept = |k: &Kept, first: u16, count: u16| {
            for port in first - 1..=first + count {
                let inside = (first..first + count).contains(&port);
                assert_eq!(k.touches(port, Width::One), inside, "{port:#x}");
            }
        };
        for (short, form, length) in [
            (48, 0, 0),
            (56, 148, 88),
            (60, 160, 88),
            (64, 172, 89),
            (68, 184, 89),
            (72, 196, 90),
            (80, 220, 92),
            (84, 232, 93),
            (0, 116, 0),
            (0, 244, 0),
            (0, 256, 0),
        ] {
            let says: &[u8] = &[8];
            let count = if length == 0 { 1 } else { 8 };
            let length = if length == 0 { 53 } else { length };
            if short != 0 {
                let k = read(276, &[(short, &[0, 0x60, 0, 0]), (length, says)]);
                kept(&k, 0x6000, count);
            }
            if form != 0 {
                let k = read(276, &[(form, &long(1, 32, 0x7000)), (length, says)]);
                kept(&k, 0x7000, count.max(4));
                // In memory it is no port.
                let k = read(276, &[(form, &long(0, 32, 0x7000)), (length, says)]);
                assert_eq!(k, Kept::ALWAYS);
            }
        }
        // The first version's table ends before the long forms.
        let k = read(
            116,
            &[(48, &[0xb7, 0, 0, 0]), (64, &[4, 6, 0, 0]), (89, &[2])],
        );
        kept(&k, 0xb7, 1);
        kept(&k, 0x604, 2);
        // No ports: nought, and past the last; one that would reach
        // past it is kept as far as there are ports.
        let k = read(
            276,
            &[(56, &[0, 0, 1, 0]), (88, &[4]), (116, &long(1, 8, 0))],
        );
        assert_eq!(k, Kept::ALWAYS);
        let k = read(276, &[(56, &[0xfe, 0xff, 0, 0]), (88, &[0xff])]);
        assert!(k.touches(0xffff, Width::One) && !k.touches(0xfffd, Width::One));
    }

    /// The root pointer at `BASE`, then the root table, then the
    /// tables, each at a multiple of 16.
    fn firmware(tables: &[Vec<u8>]) -> Image {
        let mut bytes = vec![0u8; 48];
        let xsdt_at = bytes.len();
        let xsdt_len = 36 + 8 * tables.len();
        let mut at = (xsdt_at + xsdt_len + 15) & !15;
        let mut entries = Vec::new();
        let mut placed = Vec::new();
        for t in tables {
            entries.extend_from_slice(&(BASE + at as u64).to_le_bytes());
            placed.push((at, t));
            at = (at + t.len() + 15) & !15;
        }
        bytes.resize(at, 0);
        let xsdt = table(b"XSDT", &entries);
        bytes[xsdt_at..xsdt_at + xsdt.len()].copy_from_slice(&xsdt);
        for (at, t) in placed {
            bytes[at..at + t.len()].copy_from_slice(t);
        }
        bytes[..8].copy_from_slice(b"RSD PTR ");
        bytes[15] = 2;
        bytes[20..24].copy_from_slice(&36u32.to_le_bytes());
        bytes[24..32].copy_from_slice(&(BASE + xsdt_at as u64).to_le_bytes());
        bytes[8] = 0u8.wrapping_sub(sum(&bytes[..20]));
        bytes[32] = 0u8.wrapping_sub(sum(&bytes[..36]));
        Image { base: BASE, bytes }
    }

    fn lapic(id: u8, flags: u32) -> Vec<u8> {
        let mut e = vec![0, 8, id, id];
        e.extend_from_slice(&flags.to_le_bytes());
        e
    }

    fn x2apic(id: u32, flags: u32) -> Vec<u8> {
        let mut e = vec![9, 16, 0, 0];
        e.extend_from_slice(&id.to_le_bytes());
        e.extend_from_slice(&flags.to_le_bytes());
        e.extend_from_slice(&id.to_le_bytes());
        e
    }

    fn madt(entries: &[Vec<u8>]) -> Vec<u8> {
        let mut body = 0xfee0_0000u32.to_le_bytes().to_vec();
        body.extend_from_slice(&1u32.to_le_bytes());
        for e in entries {
            body.extend_from_slice(e);
        }
        table(b"APIC", &body)
    }

    fn processors(entries: &[Vec<u8>]) -> Result<Processors, Error> {
        let fw = firmware(&[madt(entries)]);
        let root = Root::find(&fw, BASE)?;
        Processors::read(&fw, &root.needed(&fw, b"APIC")?)
    }

    #[test]
    fn the_root_pointer_must_be_one_and_lead_to_a_root_table() {
        let good = firmware(&[madt(&[lapic(0, 1)])]);
        assert!(Root::find(&good, BASE).is_ok());
        // Every byte of the pointer and of the root table's header
        // counts: a changed one is a wrong signature, length, revision
        // or sum.
        for i in (0..36).chain(48..48 + 36) {
            let mut fw = firmware(&[madt(&[lapic(0, 1)])]);
            fw.bytes[i] ^= 0x10;
            assert!(Root::find(&fw, BASE).is_err(), "byte {i}");
        }
        // Revision 1 has no 64-bit root table, whatever its sum.
        let mut old = firmware(&[madt(&[lapic(0, 1)])]);
        old.bytes[15] = 1;
        old.bytes[8] = old.bytes[8].wrapping_add(1);
        old.bytes[32] = old.bytes[32].wrapping_add(1);
        assert_eq!(Root::find(&old, BASE), Err(Error::BadRoot));
        // Not memory at all.
        assert_eq!(Root::find(&good, BASE - 8), Err(Error::NotMemory(BASE - 8)));
        assert!(Root::find(&good, u64::MAX - 3).is_err());
    }

    #[test]
    fn a_table_is_found_by_its_signature_and_must_add_up() {
        let other = table(b"HPET", &[1, 2, 3]);
        let fw = firmware(&[other.clone(), madt(&[lapic(0, 1)])]);
        let root = Root::find(&fw, BASE).unwrap();
        let found = root.table(&fw, b"APIC").unwrap().unwrap();
        assert_eq!((found.signature, found.len), (*b"APIC", 36 + 8 + 8));
        assert_eq!(root.table(&fw, b"MCFG"), Ok(None));
        assert_eq!(root.needed(&fw, b"MCFG"), Err(Error::Missing(*b"MCFG")));
        // The table asked for, with one byte changed: refused. Another
        // table's fault is not this one's.
        let mut bad = firmware(&[other, madt(&[lapic(0, 1)])]);
        let at = (found.at - BASE) as usize;
        bad.bytes[at + 40] ^= 1;
        assert_eq!(root.table(&bad, b"APIC"), Err(Error::BadTable(*b"APIC")));
        assert!(root.table(&bad, b"HPET").unwrap().is_some());
        let hpet = (root.table(&fw, b"HPET").unwrap().unwrap().at - BASE) as usize;
        let mut bad = firmware(&[table(b"HPET", &[1, 2, 3]), madt(&[lapic(0, 1)])]);
        bad.bytes[hpet + 37] ^= 1;
        assert!(root.table(&bad, b"APIC").unwrap().is_some());
        assert_eq!(root.table(&bad, b"HPET"), Err(Error::BadTable(*b"HPET")));
        // A length below the header, and one above the bound.
        for len in [35u32, MAX_TABLE + 1, u32::MAX] {
            let mut fw = firmware(&[madt(&[lapic(0, 1)])]);
            let root = Root::find(&fw, BASE).unwrap();
            let at = (root.table(&fw, b"APIC").unwrap().unwrap().at - BASE) as usize;
            fw.bytes[at + 4..at + 8].copy_from_slice(&len.to_le_bytes());
            assert_eq!(root.table(&fw, b"APIC"), Err(Error::BadTable(*b"APIC")));
        }
        // A root table with a pointer to nowhere: the table asked for
        // may be the one that cannot be read, so nothing is found.
        let mut fw = firmware(&[table(b"HPET", &[]), madt(&[lapic(0, 1)])]);
        fw.bytes[48 + 36..48 + 44].copy_from_slice(&1u64.to_le_bytes());
        let sum_at = 48 + 9;
        fw.bytes[sum_at] = 0;
        fw.bytes[sum_at] = 0u8.wrapping_sub(sum(&fw.bytes[48..48 + 36 + 16]));
        let root = Root::find(&fw, BASE).unwrap();
        assert_eq!(root.table(&fw, b"APIC"), Err(Error::NotMemory(1)));
        // Two tables with one signature: one of them is not the truth.
        let twice = firmware(&[
            madt(&[lapic(0, 1)]),
            table(b"HPET", &[]),
            madt(&[lapic(0, 1), lapic(1, 1)]),
        ]);
        let root = Root::find(&twice, BASE).unwrap();
        assert_eq!(root.table(&twice, b"APIC"), Err(Error::TooMany(*b"APIC")));
        assert!(root.table(&twice, b"HPET").unwrap().is_some());
    }

    /// An entry with the number that means every processor is no
    /// processor, whatever its flags: started, it would be a reset
    /// sent to all of them, the sender too. Boards list such entries
    /// for places that are empty; they are passed over and counted.
    #[test]
    fn the_number_that_means_every_processor_is_no_processor() {
        for flags in [0, 1, 2, 3] {
            let p = processors(&[
                x2apic(0, 1),
                x2apic(u32::MAX, flags),
                lapic(0xff, flags),
                x2apic(5, 1),
            ])
            .unwrap();
            assert_eq!(p.ids(), [0, 5], "flags {flags}");
            assert_eq!(p.passed_over(), 2);
        }
        // The numbers beside it are processors like any other.
        let p = processors(&[x2apic(0, 1), x2apic(u32::MAX - 1, 1), lapic(0xfe, 1)]).unwrap();
        assert_eq!(p.ids(), [0, u32::MAX - 1, 0xfe]);
        assert_eq!(p.passed_over(), 0);
        // Nothing but such entries: no processor is listed.
        assert_eq!(
            processors(&[x2apic(u32::MAX, 1)]).map(|_| ()),
            Err(Error::Missing(*b"APIC"))
        );
    }

    #[test]
    fn processors_are_those_that_run_or_can_each_once() {
        let io = |id: u8, address: u32, first: u32| {
            let mut e = vec![1, 12, id, 0];
            e.extend_from_slice(&address.to_le_bytes());
            e.extend_from_slice(&first.to_le_bytes());
            e
        };
        let moved = vec![2, 10, 0, 0, 2, 0, 0, 0, 5, 0];
        let p = processors(&[
            lapic(0, 1),
            lapic(1, 0),
            lapic(2, 2),
            // Not running, but it can be started.
            lapic(3, 2),
            // Listed both ways, as firmware does.
            x2apic(2, 1),
            x2apic(300, 1),
            x2apic(301, 0),
            x2apic(302, 2),
            io(9, 0xfec0_0000, 0),
            io(10, 0xfec0_1000, 24),
            moved,
            // A kind the kernel has no use for, skipped by its length.
            vec![4, 6, 0xff, 0, 0, 1],
            vec![0x80, 3, 7],
        ])
        .unwrap();
        assert_eq!(p.ids(), [0, 2, 3, 300, 302]);
        assert_eq!(
            p.io_apics(),
            [
                IoApic {
                    id: 9,
                    address: 0xfec0_0000,
                    first: 0
                },
                IoApic {
                    id: 10,
                    address: 0xfec0_1000,
                    first: 24
                }
            ]
        );
        assert_eq!(
            p.overrides(),
            [Override {
                source: 0,
                global: 2,
                flags: 5
            }]
        );
        // None that runs: no machine.
        assert_eq!(processors(&[lapic(0, 0)]), Err(Error::Missing(*b"APIC")));
        assert_eq!(processors(&[]), Err(Error::Missing(*b"APIC")));
    }

    #[test]
    fn a_processor_table_that_is_wrong_or_too_large_is_refused_whole() {
        let bad = Err(Error::BadEntry(*b"APIC"));
        // An entry of no length would never end; one shorter than its
        // kind; one that runs past the end of the table.
        assert_eq!(processors(&[lapic(0, 1), vec![0x80, 0]]), bad);
        assert_eq!(processors(&[lapic(0, 1), vec![0x80, 1]]), bad);
        assert_eq!(processors(&[vec![0, 6, 0, 0, 1, 0]]), bad);
        assert_eq!(
            processors(&[vec![9, 12, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0]]),
            bad
        );
        assert_eq!(
            processors(&[lapic(0, 1), vec![1, 8, 0, 0, 0, 0, 0, 0]]),
            bad
        );
        assert_eq!(processors(&[lapic(0, 1), vec![2, 4, 0, 0]]), bad);
        assert_eq!(processors(&[lapic(0, 1), vec![0x80, 40, 0]]), bad);
        assert_eq!(processors(&[lapic(0, 1), vec![0x80]]), bad);
        // As many as there is room for, and one more: not cut short.
        let many = |n: u32| (0..n).map(|i| x2apic(i, 1)).collect::<Vec<_>>();
        assert_eq!(processors(&many(63)).unwrap().ids().len(), MAX_PROCESSORS);
        assert_eq!(processors(&many(64)), Err(Error::TooMany(*b"APIC")));
        // One that cannot run takes no room.
        let mut with_off = many(63);
        with_off.push(x2apic(999, 0));
        assert_eq!(processors(&with_off).unwrap().ids().len(), 63);
        let io = vec![1, 12, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let mut nine = vec![lapic(0, 1)];
        nine.extend(std::iter::repeat_n(io, 9));
        assert_eq!(processors(&nine), Err(Error::TooMany(*b"APIC")));
    }

    fn mcfg(ranges: &[(u64, u16, u8, u8)]) -> Result<ConfigSpaces, Error> {
        let mut body = vec![0u8; 8];
        for (base, segment, first, last) in ranges {
            body.extend_from_slice(&base.to_le_bytes());
            body.extend_from_slice(&segment.to_le_bytes());
            body.extend_from_slice(&[*first, *last, 0, 0, 0, 0]);
        }
        let fw = firmware(&[table(b"MCFG", &body)]);
        let root = Root::find(&fw, BASE)?;
        ConfigSpaces::read(&fw, &root.needed(&fw, b"MCFG")?)
    }

    #[test]
    fn configuration_space_is_whole_ranges_that_do_not_share_a_bus() {
        let c = mcfg(&[(0xe000_0000, 0, 0, 255), (0x1_0000_0000, 1, 16, 31)]).unwrap();
        let [a, b] = c.ranges() else { panic!() };
        assert_eq!(a.function(0, 0, 0), Some(0xe000_0000));
        assert_eq!(a.function(255, 31, 7), Some(0xe000_0000 + 0x0fff_f000));
        assert_eq!(
            a.function(1, 2, 3),
            Some(0xe000_0000 + 0x10_0000 + 0x1_0000 + 0x3000)
        );
        assert_eq!((a.function(0, 32, 0), a.function(0, 0, 8)), (None, None));
        assert_eq!((b.function(15, 0, 0), b.function(32, 0, 0)), (None, None));
        assert_eq!(b.function(16, 0, 0), Some(0x1_0000_0000 + (16 << 20)));
        assert_eq!(mcfg(&[]).unwrap().ranges(), []);
        let bad = Err(Error::BadEntry(*b"MCFG"));
        assert_eq!(mcfg(&[(0xe000_0000, 0, 9, 8)]), bad);
        assert_eq!(mcfg(&[(0xe000_1000, 0, 0, 8)]), bad);
        assert_eq!(mcfg(&[(!0xf_ffff_u64, 0, 0, 8)]), bad);
        // The same bus of the same segment twice; the same buses of
        // another segment are another matter.
        assert_eq!(mcfg(&[(0xe000_0000, 0, 0, 8), (0xf000_0000, 0, 8, 9)]), bad);
        assert!(mcfg(&[(0xe000_0000, 0, 0, 8), (0xf000_0000, 1, 8, 9)]).is_ok());
        let nine: Vec<_> = (0..9).map(|i| (0xe000_0000, i, 0, 0)).collect();
        assert_eq!(mcfg(&nine), Err(Error::TooMany(*b"MCFG")));
        // Not a whole number of entries.
        let fw = firmware(&[table(b"MCFG", &[0u8; 8 + 15])]);
        let root = Root::find(&fw, BASE).unwrap();
        let t = root.needed(&fw, b"MCFG").unwrap();
        assert_eq!(ConfigSpaces::read(&fw, &t), bad);
    }

    /// A block that describes an IOMMU: its kind, function, where its
    /// capability is, its registers, its segment, and device entries.
    fn ivhd(kind: u8, function: u16, cap: u16, base: u64, segment: u16, devices: usize) -> Vec<u8> {
        let header = if kind == 0x10 { 24 } else { 40 };
        let mut b = vec![0u8; header + devices];
        b[0] = kind;
        b[2..4].copy_from_slice(&((header + devices) as u16).to_le_bytes());
        b[4..6].copy_from_slice(&function.to_le_bytes());
        b[6..8].copy_from_slice(&cap.to_le_bytes());
        b[8..16].copy_from_slice(&base.to_le_bytes());
        b[16..18].copy_from_slice(&segment.to_le_bytes());
        b
    }

    /// An IVHD block with these device entries.
    fn ivhd_with(kind: u8, function: u16, base: u64, segment: u16, entries: &[u8]) -> Vec<u8> {
        let mut b = ivhd(kind, function, 0x40, base, segment, entries.len());
        let header = b.len() - entries.len();
        b[header..].copy_from_slice(entries);
        b
    }

    /// A device entry of four bytes, and one of eight with a second
    /// device number.
    fn short(kind: u8, device: u16) -> Vec<u8> {
        let d = device.to_le_bytes();
        vec![kind, d[0], d[1], 0]
    }

    fn long(kind: u8, device: u16, second: u16) -> Vec<u8> {
        let (d, s) = (device.to_le_bytes(), second.to_le_bytes());
        vec![kind, d[0], d[1], 0, 0, s[0], s[1], 0]
    }

    fn ivmd(kind: u8, flags: u8, device: u16, last: u16, start: u64, length: u64) -> Vec<u8> {
        let mut b = vec![0u8; 32];
        b[0] = kind;
        b[1] = flags;
        b[2..4].copy_from_slice(&32u16.to_le_bytes());
        b[4..6].copy_from_slice(&device.to_le_bytes());
        b[6..8].copy_from_slice(&last.to_le_bytes());
        b[16..24].copy_from_slice(&start.to_le_bytes());
        b[24..32].copy_from_slice(&length.to_le_bytes());
        b
    }

    fn ivrs(blocks: &[Vec<u8>]) -> Result<Iommus, Error> {
        let mut body = vec![0u8; 12];
        for b in blocks {
            body.extend_from_slice(b);
        }
        let fw = firmware(&[table(b"IVRS", &body)]);
        let root = Root::find(&fw, BASE)?;
        Iommus::read(&fw, &root.needed(&fw, b"IVRS")?)
    }

    /// One bit of the table's own word, and no other.
    #[test]
    fn whether_the_firmware_guarded_memory_is_read_from_its_bit() {
        for bit in 0..96u32 {
            let mut body = vec![0u8; 12];
            body[(bit / 8) as usize] = 1 << (bit % 8);
            body.extend(ivhd(0x10, 2, 0x40, 0xfeb8_0000, 0, 8));
            let fw = firmware(&[table(b"IVRS", &body)]);
            let root = Root::find(&fw, BASE).unwrap();
            let read = Iommus::read(&fw, &root.needed(&fw, b"IVRS").unwrap()).unwrap();
            assert_eq!(read.guarded(), bit == 1, "bit {bit}");
        }
    }

    #[test]
    fn an_iommu_described_three_times_is_one_and_what_firmware_asks_is_listed() {
        let v = ivrs(&[
            ivhd(0x10, 0x0002, 0x40, 0xfeb8_0000, 0, 8),
            ivhd(0x11, 0x0002, 0x40, 0xfeb8_0000, 0, 16),
            ivhd(0x40, 0x0002, 0x40, 0xfeb8_0000, 0, 0),
            ivhd(0x11, 0x0002, 0x40, 0xfec8_0000, 1, 4),
            ivmd(0x21, 0x0d, 0x0030, 0, 0x9000_0000, 0x1_0000),
            ivmd(0x22, 0x01, 0x0100, 0x01ff, 0xa000_0000, 0x2000),
        ])
        .unwrap();
        assert_eq!(
            v.units(),
            [
                Iommu {
                    base: 0xfeb8_0000,
                    segment: 0,
                    function: 2,
                    capability: 0x40,
                    kind: 0x40
                },
                Iommu {
                    base: 0xfec8_0000,
                    segment: 1,
                    function: 2,
                    capability: 0x40,
                    kind: 0x11
                }
            ]
        );
        let [one, range] = v.asked() else { panic!() };
        assert_eq!(
            (one.kind, one.flags, one.device, one.start, one.length),
            (0x21, 0x0d, 0x30, 0x9000_0000, 0x1_0000)
        );
        assert_eq!((range.kind, range.device, range.last), (0x22, 0x100, 0x1ff));
        // A newer description first: the kind stays the newest.
        let v = ivrs(&[
            ivhd(0x40, 2, 0x40, 0xfeb8_0000, 0, 0),
            ivhd(0x10, 2, 0x40, 0xfeb8_0000, 0, 0),
        ])
        .unwrap();
        assert_eq!(v.units().iter().map(|u| u.kind).collect::<Vec<_>>(), [0x40]);
    }

    #[test]
    fn an_iommu_table_that_is_wrong_or_too_large_is_refused_whole() {
        let bad = Err(Error::BadEntry(*b"IVRS"));
        let good = || ivhd(0x11, 2, 0x40, 0xfeb8_0000, 0, 0);
        assert!(ivrs(&[good()]).is_ok());
        assert_eq!(ivrs(&[]), Err(Error::Missing(*b"IVRS")));
        let asked_only = ivmd(0x20, 1, 0, 0, 0x1000, 0x1000);
        assert_eq!(ivrs(&[asked_only]), Err(Error::Missing(*b"IVRS")));
        // Two descriptions of one IOMMU that differ; two IOMMUs with
        // the same registers.
        assert_eq!(ivrs(&[good(), ivhd(0x40, 2, 0x40, 0xfeb9_0000, 0, 0)]), bad);
        assert_eq!(ivrs(&[good(), ivhd(0x40, 2, 0x44, 0xfeb8_0000, 0, 0)]), bad);
        assert_eq!(ivrs(&[good(), ivhd(0x11, 3, 0x40, 0xfeb8_0000, 0, 0)]), bad);
        // Registers nowhere, or not on a page boundary.
        assert_eq!(ivrs(&[ivhd(0x11, 2, 0x40, 0, 0, 0)]), bad);
        assert_eq!(ivrs(&[ivhd(0x11, 2, 0x40, 0xfeb8_0800, 0, 0)]), bad);
        // A kind there is not, a block shorter than its kind, a block
        // of no length, one past the end.
        let mut odd = good();
        odd[0] = 0x12;
        assert_eq!(ivrs(&[good(), odd]), bad);
        for (kind, len) in [
            (0x10u8, 23u16),
            (0x11, 39),
            (0x40, 24),
            (0x21, 31),
            (0x11, 0),
        ] {
            let mut short = vec![0u8; 48];
            short[0] = kind;
            short[2..4].copy_from_slice(&len.to_le_bytes());
            short[8..16].copy_from_slice(&0xfeb8_0000u64.to_le_bytes());
            assert_eq!(ivrs(&[good(), short]), bad, "{kind:#x} {len}");
        }
        let mut long = good();
        long[2..4].copy_from_slice(&41u16.to_le_bytes());
        assert_eq!(ivrs(&[long]), bad);
        assert_eq!(ivrs(&[good(), vec![0x11, 0, 40]]), bad);
        // More than there is room for.
        let units: Vec<_> = (0..9)
            .map(|i| ivhd(0x11, 2, 0x40, 0xfeb8_0000 + (i << 16), i as u16, 0))
            .collect();
        assert_eq!(ivrs(&units[..8]).unwrap().units().len(), MAX_IOMMUS);
        assert_eq!(ivrs(&units), Err(Error::TooMany(*b"IVRS")));
        let mut asked = vec![good()];
        asked.extend((0..17).map(|i| ivmd(0x21, 1, i, 0, 0x1000, 0x1000)));
        assert_eq!(ivrs(&asked[..17]).unwrap().asked().len(), MAX_ASKED);
        assert_eq!(ivrs(&asked), Err(Error::TooMany(*b"IVRS")));
    }

    /// Whatever the firmware's memory holds, reading it ends with an
    /// answer: tables with bytes changed at random, sums made good
    /// again so that the content is what is read, and memory cut
    /// short. No panic, no endless walk, and never more than there is
    /// room for.
    #[test]
    fn tables_changed_at_random_are_read_or_refused_and_nothing_else() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let (mut read, mut refused) = ([0u32; 3], [0u32; 3]);
        for round in 0..30_000 {
            let mut ivrs_body = vec![0u8; 12];
            ivrs_body.extend(ivhd(0x10, 2, 0x40, 0xfeb8_0000, 0, 8));
            ivrs_body.extend(ivhd(0x11, 2, 0x40, 0xfeb8_0000, 0, 8));
            ivrs_body.extend(ivmd(0x21, 1, 3, 0, 0x1000, 0x1000));
            let mut mcfg_body = vec![0u8; 8];
            mcfg_body.extend_from_slice(&0xe000_0000u64.to_le_bytes());
            mcfg_body.extend_from_slice(&[0, 0, 0, 255, 0, 0, 0, 0]);
            let mut bodies = [
                (*b"APIC", {
                    let m = madt(&[lapic(0, 1), x2apic(1, 1), vec![4, 6, 0, 0, 0, 1]]);
                    m[36..].to_vec()
                }),
                (*b"MCFG", mcfg_body),
                (*b"IVRS", ivrs_body),
            ];
            for (_, body) in &mut bodies {
                for _ in 0..1 + next() % 4 {
                    let i = (next() % body.len() as u64) as usize;
                    body[i] = match next() % 4 {
                        0 => 0,
                        1 => 0xff,
                        2 => body[i].wrapping_add(1),
                        _ => next() as u8,
                    };
                }
                if next() % 8 == 0 {
                    body.truncate((next() % (body.len() as u64 + 1)) as usize);
                }
            }
            let tables: Vec<_> = bodies.iter().map(|(s, b)| table(s, b)).collect();
            let mut fw = firmware(&tables);
            // Sometimes the memory ends early.
            if round % 16 == 0 {
                let keep = 48 + (next() % (fw.bytes.len() as u64 - 48)) as usize;
                fw.bytes.truncate(keep);
            }
            let Ok(root) = Root::find(&fw, BASE) else {
                continue;
            };
            let mut note = |n: usize, ok: bool| {
                if ok {
                    read[n] += 1;
                } else {
                    refused[n] += 1;
                }
            };
            let t = |s: &[u8; 4]| root.table(&fw, s).ok().flatten();
            if let Some(t) = t(b"APIC") {
                let r = Processors::read(&fw, &t);
                note(0, r.is_ok());
                if let Ok(p) = r {
                    assert!(!p.ids().is_empty() && p.ids().len() <= MAX_PROCESSORS);
                    let mut ids = p.ids().to_vec();
                    ids.sort_unstable();
                    ids.dedup();
                    assert_eq!(ids.len(), p.ids().len());
                }
            }
            if let Some(t) = t(b"MCFG") {
                let r = ConfigSpaces::read(&fw, &t);
                note(1, r.is_ok());
                if let Ok(c) = r {
                    for range in c.ranges() {
                        assert!(range.first_bus <= range.last_bus && range.base & 0xf_ffff == 0);
                    }
                }
            }
            if let Some(t) = t(b"IVRS") {
                let r = Iommus::read(&fw, &t);
                note(2, r.is_ok());
                if let Ok(v) = r {
                    assert!(!v.units().is_empty());
                    for u in v.units() {
                        assert!(u.base != 0 && u.base & 0xfff == 0);
                    }
                }
            }
        }
        // Each reader both took and refused changed tables: the run
        // reached past the checksums.
        for n in 0..3 {
            assert!(read[n] > 1000 && refused[n] > 1000, "{read:?} {refused:?}");
        }
    }

    #[test]
    fn the_devices_an_iommu_stands_before_are_those_its_entries_name() {
        let entries = [
            short(0x00, 0),
            short(0x02, 0x0010),
            short(0x03, 0x0100),
            short(0x04, 0x01ff),
            long(0x42, 0x0208, 0x0200),
            long(0x43, 0x0300, 0x0018),
            short(0x04, 0x030f),
            long(0x46, 0x0400, 0),
            long(0x47, 0x0500, 0),
            short(0x04, 0x0500),
            // An interrupt controller: its number is the second one.
            long(0x48, 0, 0x00a0),
            // A kind that says its own length, with three bytes more.
            {
                let mut named = vec![0u8; 25];
                named[0] = 0xf0;
                named[1] = 0x99;
                named[21] = 3;
                named
            },
            // Kinds of each size the kernel does not know: passed over
            // by their length, and they cover nothing.
            vec![0x05, 0x77, 0x07, 0],
            vec![0x7f, 0x78, 0x07, 0, 0, 0, 0, 0],
            vec![0x80; 16],
            vec![0xc1; 32],
            short(0x02, 0x0600),
        ]
        .concat();
        let v = ivrs(&[
            ivhd_with(0x11, 2, 0xfeb8_0000, 0, &entries),
            // The same again in the older block: nothing is listed twice.
            ivhd_with(0x10, 2, 0xfeb8_0000, 0, &entries[..16]),
            ivhd_with(0x11, 2, 0xfec8_0000, 7, &short(0x02, 0x0010)),
        ])
        .unwrap();
        let on = |segment, first, last| Covered {
            segment,
            first,
            last,
        };
        assert_eq!(
            v.covered(),
            [
                on(0, 0x0010, 0x0010),
                on(0, 0x0100, 0x01ff),
                on(0, 0x0208, 0x0208),
                on(0, 0x0300, 0x030f),
                on(0, 0x0400, 0x0400),
                on(0, 0x0500, 0x0500),
                on(0, 0x00a0, 0x00a0),
                on(0, 0x0600, 0x0600),
                on(7, 0x0010, 0x0010),
            ]
        );
        assert_eq!(
            v.aliases(),
            [
                Alias {
                    of: on(0, 0x0208, 0x0208),
                    alias: 0x0200
                },
                Alias {
                    of: on(0, 0x0300, 0x030f),
                    alias: 0x0018
                },
            ]
        );
        for (segment, function, covered) in [
            (0, 0x0010, true),
            (0, 0x0011, false),
            (0, 0x00ff, false),
            (0, 0x0100, true),
            (0, 0x01ff, true),
            (0, 0x0200, false),
            (0, 0x030f, true),
            (0, 0x0310, false),
            (0, 0x0777, false),
            (0, 0x0778, false),
            (0, 0x0099, false),
            (7, 0x0010, true),
            (7, 0x0100, false),
            (1, 0x0010, false),
        ] {
            assert_eq!(
                v.covers(segment, function),
                covered,
                "{segment} {function:#x}"
            );
        }
        // One entry for every function of the segment.
        let all = ivrs(&[ivhd_with(0x11, 2, 0xfeb8_0000, 3, &short(0x01, 0))]).unwrap();
        assert!(all.covers(3, 0) && all.covers(3, u16::MAX) && !all.covers(0, 0));
    }

    #[test]
    fn device_entries_that_do_not_fit_together_are_refused() {
        let bad = Err(Error::BadEntry(*b"IVRS"));
        let block =
            |entries: &[Vec<u8>]| ivrs(&[ivhd_with(0x11, 2, 0xfeb8_0000, 0, &entries.concat())]);
        assert!(block(&[short(0x03, 1), short(0x04, 1)]).is_ok());
        // An end with no beginning, a beginning with no end, two
        // beginnings, an end before its beginning.
        assert_eq!(block(&[short(0x04, 1)]), bad);
        assert_eq!(block(&[short(0x03, 1)]), bad);
        assert_eq!(
            block(&[short(0x03, 1), long(0x43, 2, 0), short(0x04, 9)]),
            bad
        );
        assert_eq!(block(&[short(0x03, 5), short(0x04, 4)]), bad);
        // An entry that runs past the end of its block.
        assert_eq!(block(&[vec![0x42, 1, 0, 0]]), bad);
        assert_eq!(block(&[vec![0xf0; 22]]), bad);
        assert_eq!(block(&[short(0x02, 1), vec![0x80; 12]]), bad);
        // Nor does it run on into the block that follows.
        let two = |entries: &[u8]| {
            ivrs(&[
                ivhd_with(0x11, 2, 0xfeb8_0000, 0, entries),
                ivhd(0x11, 3, 0x40, 0xfec8_0000, 0, 8),
            ])
        };
        assert!(two(&short(0x02, 1)).is_ok());
        assert_eq!(two(&[0x42, 1, 0, 0]), bad);
        // More ranges, or more aliases, than there is room for.
        let many = |n: u16| (0..n).map(|i| short(0x02, i * 2)).collect::<Vec<_>>();
        assert_eq!(block(&many(128)).unwrap().covered().len(), MAX_COVERED);
        assert_eq!(block(&many(129)), Err(Error::TooMany(*b"IVRS")));
        let many = |n: u16| (0..n).map(|i| long(0x42, i, 0x100)).collect::<Vec<_>>();
        assert_eq!(block(&many(32)).unwrap().aliases().len(), MAX_ALIASES);
        assert_eq!(block(&many(33)), Err(Error::TooMany(*b"IVRS")));
    }

    /// PCI configuration space with some functions in it: for each,
    /// its class and whether its device has more functions.
    struct Config(Vec<(u64, [u8; 2], bool)>);

    impl Bytes for Config {
        fn read(&self, at: u64, into: &mut [u8]) -> Result<(), Error> {
            let found = self.0.iter().find(|f| f.0 == at & !0xfff);
            for (i, b) in into.iter_mut().enumerate() {
                *b = match (found, (at & 0xfff) + i as u64) {
                    (None, _) => 0xff,
                    (Some(_), 0) => 0x22,
                    (Some(_), 1) => 0x10,
                    (Some(f), 0x0a) => f.1[0],
                    (Some(f), 0x0b) => f.1[1],
                    (Some(f), 0x0e) => u8::from(f.2) << 7,
                    _ => 0,
                };
            }
            Ok(())
        }
    }

    #[test]
    fn a_machine_with_a_device_no_iommu_stands_before_is_refused() {
        const ECAM: u64 = 0xe000_0000;
        let spaces = mcfg(&[(ECAM, 0, 0, 3), (0x1_0000_0000, 5, 0, 0)]).unwrap();
        let at =
            |bus: u64, device: u64, function: u64| ECAM | bus << 20 | device << 15 | function << 12;
        let number = |bus: u16, device: u16, function: u16| bus << 8 | device << 3 | function;
        let other: [u8; 2] = [0x00, 0x02];
        let iommus = ivrs(&[ivhd_with(
            0x11,
            number(0, 0, 2),
            0xfeb8_0000,
            0,
            &[
                short(0x02, number(0, 0, 0)),
                short(0x03, number(0, 1, 0)),
                short(0x04, number(1, 31, 7)),
                short(0x02, number(3, 4, 0)),
            ]
            .concat(),
        )])
        .unwrap();
        let good = || {
            vec![
                (at(0, 0, 0), [0x00, 0x06], true),
                // The IOMMU itself: listed, and before nothing stands.
                (at(0, 0, 2), [0x06, 0x08], false),
                (at(0, 1, 0), other, false),
                (at(1, 0, 0), other, true),
                (at(1, 0, 7), other, false),
                (at(3, 4, 0), other, false),
            ]
        };
        let check = |functions: Vec<(u64, [u8; 2], bool)>| {
            every_function_is_behind_an_iommu(&Config(functions), &spaces, &iommus)
        };
        assert_eq!(check(good()), Ok(()));
        // One function more that nothing covers: on a bus of its own,
        // beside a covered one, as a later function of a device.
        for (bus, device, function) in [(2u16, 0u16, 0u16), (3, 5, 0), (0, 0, 1), (3, 31, 0)] {
            let mut with = good();
            with.push((at(bus.into(), device.into(), function.into()), other, false));
            assert_eq!(
                check(with),
                Err(Error::Uncovered(0, number(bus, device, function))),
                "{bus}:{device}.{function}"
            );
        }
        // A function behind a device that says it has only one is not
        // looked for; it answers with the first one's registers.
        let mut with = good();
        with.push((at(3, 4, 2), other, false));
        assert_eq!(check(with), Ok(()));
        // A second IOMMU the table does not list, covered or not.
        for place in [at(1, 0, 3), at(2, 0, 0)] {
            let mut with = good();
            with.push((place, [0x06, 0x08], false));
            assert!(matches!(check(with), Err(Error::HiddenIommu(0, _))));
        }
        // Another segment has its own devices and its own IOMMU.
        let mut with = good();
        with.push((0x1_0000_0000, other, false));
        assert_eq!(check(with), Err(Error::Uncovered(5, 0)));
        // The function with the IOMMU's number there is not the IOMMU.
        let mut with = good();
        with.push((0x1_0000_0000 + (2 << 12), other, false));
        with.push((0x1_0000_0000, [0x00, 0x06], true));
        let all_of_five = ivrs(&[
            ivhd_with(0x11, number(0, 0, 2), 0xfeb8_0000, 0, &short(0x01, 0)),
            ivhd_with(0x11, number(1, 0, 0), 0xfec8_0000, 5, &short(0x02, 0)),
        ])
        .unwrap();
        assert_eq!(
            every_function_is_behind_an_iommu(&Config(with), &spaces, &all_of_five),
            Err(Error::Uncovered(5, 2))
        );
    }
}
