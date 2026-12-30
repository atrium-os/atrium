//! PCI configuration space, as far as the kernel itself reads and
//! writes it: finding the functions there are, switching off their
//! right to write to memory before the IOMMU is on, and reading where
//! their registers lie (hardware layer design §5e, H5-2 and H5-8).
//!
//! Everything else in configuration space is the root task's. What is
//! read here is a device's own word about itself: every value is
//! bounded before it is used, and a device that answers nonsense is
//! left out, not believed.

use crate::acpi::{ConfigSpaces, Iommus};

/// Configuration space where the firmware's table says it is, by
/// physical address. A function that is not there reads as all ones
/// and ignores writes.
pub trait Config {
    /// Two bytes; `None` if the address is not configuration space.
    fn read16(&self, at: u64) -> Option<u16>;
    /// Four bytes.
    fn read32(&self, at: u64) -> Option<u32>;
    /// Two bytes. The command register is written this way only: the
    /// status register beside it clears bits that are written as one.
    fn write16(&mut self, at: u64, value: u16);
    /// Four bytes.
    fn write32(&mut self, at: u64, value: u32);
}

/// Offsets in a function's header.
pub mod offset {
    /// The vendor's number; all ones where there is no function.
    pub const VENDOR: u64 = 0x00;
    /// The command register.
    pub const COMMAND: u64 = 0x04;
    /// The class: subclass in the low byte, class in the high.
    pub const CLASS: u64 = 0x0a;
    /// The header's layout, and in bit 7 whether the device has more
    /// functions than the first.
    pub const HEADER: u64 = 0x0e;
    /// The first base address register.
    pub const BARS: u64 = 0x10;
}

/// Bits of the command register.
pub mod command {
    /// The function answers at its I/O ports.
    pub const PORTS: u16 = 1 << 0;
    /// The function answers at its memory addresses.
    pub const MEMORY: u16 = 1 << 1;
    /// The function may start transfers of its own: read and write
    /// memory.
    pub const MASTER: u16 = 1 << 2;
}

/// One function that is there.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Function {
    /// Its PCI segment.
    pub segment: u16,
    /// Bus, device and function in one number.
    pub number: u16,
    /// Where its 4 KiB of configuration space are.
    pub at: u64,
    /// The header's layout: 0 a device, 1 a bridge, 2 a CardBus
    /// bridge; anything else is nothing this code reads further.
    pub layout: u8,
}

/// Call `each` for every function there is, bus by bus as the
/// firmware's table lists configuration space. Only reads are made
/// here; `each` gets the configuration space to do more. A device
/// with no first function has none, and one whose header does not say
/// "more functions" has the first only.
pub fn each<C: Config>(
    config: &mut C,
    spaces: &ConfigSpaces,
    mut each: impl FnMut(&mut C, Function),
) {
    for space in spaces.ranges() {
        for bus in space.first_bus..=space.last_bus {
            for device in 0..32u8 {
                for function in 0..8u8 {
                    let Some(at) = space.function(bus, device, function) else {
                        continue;
                    };
                    let word = |c: &C, o: u64| at.checked_add(o).and_then(|a| c.read16(a));
                    let there = word(config, offset::VENDOR).is_some_and(|v| v != 0xffff);
                    if !there {
                        if function == 0 {
                            break;
                        }
                        continue;
                    }
                    let header = word(config, offset::HEADER).unwrap_or(0);
                    each(
                        config,
                        Function {
                            segment: space.segment,
                            number: (u16::from(bus) << 8)
                                | (u16::from(device) << 3)
                                | u16::from(function),
                            at,
                            layout: u8::try_from(header & 0x7f).unwrap_or(0x7f),
                        },
                    );
                    if function == 0 && header & 0x80 == 0 {
                        break;
                    }
                }
            }
        }
    }
}

/// What a walk that switches bus mastering off found.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Quieted {
    /// How many functions there are, the IOMMUs' own not counted.
    pub functions: u32,
    /// How many of them had the bit set, and were written.
    pub cleared: u32,
    /// The first function that still has it set after the write, if
    /// any: its segment and number.
    pub deaf: Option<(u16, u16)>,
}

fn is_unit(iommus: &Iommus, f: &Function) -> bool {
    iommus
        .units()
        .iter()
        .any(|u| (u.segment, u.function) == (f.segment, f.number))
}

/// Take from every function its right to start transfers, bridges
/// included (a bridge without it passes nothing on from below), and
/// read each back. An IOMMU's own function is not touched: it writes
/// to its own logs only, and the kernel has yet to start it.
///
/// For the time between the firmware letting go and the IOMMU being
/// on. It binds a device that obeys the bit; one that does not is
/// what stays trusted for that time.
pub fn quiet<C: Config>(config: &mut C, spaces: &ConfigSpaces, iommus: Option<&Iommus>) -> Quieted {
    let mut found = Quieted::default();
    each(config, spaces, |c, f| {
        if iommus.is_some_and(|iommus| is_unit(iommus, &f)) {
            return;
        }
        found.functions = found.functions.saturating_add(1);
        let Some(at) = f.at.checked_add(offset::COMMAND) else {
            return;
        };
        let set = |c: &C| c.read16(at).is_none_or(|word| word & command::MASTER != 0);
        if !set(c) {
            return;
        }
        if let Some(word) = c.read16(at) {
            c.write16(at, word & !command::MASTER);
            found.cleared = found.cleared.saturating_add(1);
        }
        if set(c) && found.deaf.is_none() {
            found.deaf = Some((f.segment, f.number));
        }
    });
    found
}

/// The same walk with nothing written: how many functions there are,
/// or the first that may start transfers.
///
/// # Errors
/// The segment and number of a function whose bit is set, or whose
/// command register cannot be read.
pub fn all_quiet<C: Config>(
    config: &mut C,
    spaces: &ConfigSpaces,
    iommus: &Iommus,
) -> Result<u32, (u16, u16)> {
    let mut functions = 0u32;
    let mut loud = None;
    each(config, spaces, |c, f| {
        if is_unit(iommus, &f) {
            return;
        }
        functions = functions.saturating_add(1);
        let word =
            f.at.checked_add(offset::COMMAND)
                .and_then(|at| c.read16(at));
        if word.is_none_or(|word| word & command::MASTER != 0) && loud.is_none() {
            loud = Some((f.segment, f.number));
        }
    });
    match loud {
        Some(which) => Err(which),
        None => Ok(functions),
    }
}

/// Registers of a function in memory: one base address register, or
/// a pair that makes one 64-bit address.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Bar {
    /// Which register, 0 to 5; for a pair, the first.
    pub index: u8,
    /// Where the registers lie.
    pub base: u64,
    /// The size as a power of two.
    pub bits: u8,
}

/// The most base address registers a function has.
pub const MOST_BARS: usize = 6;

/// The smallest range that becomes an object: a page.
pub const LEAST_BITS: u8 = 12;

/// What became of a function's base address registers.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Bars {
    /// The ranges in memory, lowest register first.
    pub found: [Bar; MOST_BARS],
    /// How many of `found` are ranges.
    pub count: usize,
    /// How many registers were left out: ranges smaller than a page,
    /// ranges with no address given, addresses that do not fit their
    /// size or run past the end of all addresses, kinds the
    /// specification reserves. I/O ports are not counted: nothing has
    /// a port.
    pub left_out: u8,
}

impl Bars {
    /// The ranges.
    #[must_use]
    pub fn ranges(&self) -> &[Bar] {
        self.found.get(..self.count).unwrap_or(&[])
    }
}

/// Cut the pages from `base` on, `bytes` of them, into pieces that are
/// each a power of two in size and begin at a multiple of it, the
/// largest first that fits, leaving out the pages at the addresses in
/// `without`. `piece` gets each one's address and size, lowest first.
/// This is how a segment's configuration space becomes objects with
/// the pages of the kernel's own functions in none of them.
///
/// Nothing is cut of a range that is not whole pages or runs past
/// the end of all addresses.
pub fn pieces(
    base: u64,
    bytes: u64,
    without: &[u64],
    most_bits: u8,
    mut piece: impl FnMut(u64, u8),
) {
    let page = 1u64 << LEAST_BITS;
    let Some(end) = base.checked_add(bytes) else {
        return;
    };
    if !base.is_multiple_of(page) || !bytes.is_multiple_of(page) {
        return;
    }
    let clear = |from: u64, to: u64| !without.iter().any(|w| (from..to).contains(w));
    let mut at = base;
    while at < end {
        let Some(next) = at.checked_add(page) else {
            return;
        };
        if !clear(at, next) {
            at = next;
            continue;
        }
        let mut bits = LEAST_BITS;
        while bits < most_bits {
            let Some(wider) = bits.checked_add(1) else {
                break;
            };
            let fits = 1u64
                .checked_shl(u32::from(wider))
                .filter(|size| at.is_multiple_of(*size))
                .and_then(|size| at.checked_add(size))
                .is_some_and(|to| to <= end && clear(at, to));
            if !fits {
                break;
            }
            bits = wider;
        }
        piece(at, bits);
        let Some(next) = 1u64
            .checked_shl(u32::from(bits))
            .and_then(|size| at.checked_add(size))
        else {
            return;
        };
        at = next;
    }
}

/// Where the registers of a function lie in memory, and how large
/// each range is. The size is read as the specification has it:
/// all ones are written to the register and what comes back has zeros
/// where the address is the device's to decode. For that moment the
/// function must not answer at any address, so its decoding is
/// switched off and set back as it was; every register is set back as
/// it was. Bus mastering is off already ([`quiet`]) and stays off.
///
/// The expansion ROM's register is not read. Virtual functions have
/// none of their own and are not looked for.
pub fn bars<C: Config>(config: &mut C, f: &Function) -> Bars {
    let mut out = Bars::default();
    let registers: u8 = match f.layout {
        0 => 6,
        1 => 2,
        _ => return out,
    };
    let Some(command_at) = f.at.checked_add(offset::COMMAND) else {
        return out;
    };
    let Some(was) = config.read16(command_at) else {
        return out;
    };
    config.write16(
        command_at,
        was & !(command::PORTS | command::MEMORY | command::MASTER),
    );
    let place = |index: u8| {
        f.at.checked_add(offset::BARS)
            .and_then(|at| at.checked_add(u64::from(index).checked_mul(4)?))
    };
    // The register as it was, and what it says after all ones.
    let sized = |c: &mut C, index: u8| -> Option<(u32, u32)> {
        let at = place(index)?;
        let was = c.read32(at)?;
        c.write32(at, u32::MAX);
        let mask = c.read32(at);
        c.write32(at, was);
        Some((was, mask?))
    };
    let mut index = 0u8;
    while index < registers {
        let this = index;
        index = index.saturating_add(1);
        let Some((low, low_mask)) = sized(config, this) else {
            continue;
        };
        // A register nothing is behind reads zero whatever is written.
        if low_mask == 0 {
            continue;
        }
        // I/O ports.
        if low & 1 != 0 {
            continue;
        }
        let (base, mask) = match low >> 1 & 3 {
            0 => (
                u64::from(low & !0xf),
                u64::from(low_mask & !0xf) | 0xffff_ffff_0000_0000,
            ),
            2 if index < registers => {
                let second = index;
                index = index.saturating_add(1);
                let Some((high, high_mask)) = sized(config, second) else {
                    out.left_out = out.left_out.saturating_add(1);
                    continue;
                };
                (
                    u64::from(high) << 32 | u64::from(low & !0xf),
                    u64::from(high_mask) << 32 | u64::from(low_mask & !0xf),
                )
            }
            _ => {
                out.left_out = out.left_out.saturating_add(1);
                continue;
            }
        };
        // The address bits a device decodes are the upper ones, with
        // no gap: the size is one power of two.
        let size = (!mask).wrapping_add(1);
        let whole = size.is_power_of_two() && mask == !(size.wrapping_sub(1));
        let bits = u8::try_from(size.trailing_zeros()).unwrap_or(u8::MAX);
        let fits = base != 0
            && base & size.wrapping_sub(1) == 0
            && base.checked_add(size).is_some()
            && (LEAST_BITS..64).contains(&bits);
        let slot = out.found.get_mut(out.count);
        match (whole && fits, slot) {
            (true, Some(slot)) => {
                *slot = Bar {
                    index: this,
                    base,
                    bits,
                };
                out.count = out.count.saturating_add(1);
            }
            _ => out.left_out = out.left_out.saturating_add(1),
        }
    }
    config.write16(command_at, was);
    out
}

/// Offsets and numbers for finding what stands between functions.
mod apart {
    /// The status register: bit 4 says there is a list of
    /// capabilities.
    pub const STATUS: u64 = 0x06;
    pub const HAS_LIST: u16 = 1 << 4;
    /// Where the list begins.
    pub const LIST: u64 = 0x34;
    /// A bridge's buses: the one behind it, and the last behind it.
    pub const SECONDARY: u64 = 0x19;
    /// The capability of a PCI Express function; its second word
    /// says in bits 4 to 7 what kind of port it is.
    pub const EXPRESS: u16 = 0x10;
    pub const ROOT_PORT: u16 = 4;
    pub const UPSTREAM: u16 = 5;
    pub const DOWNSTREAM: u16 = 6;
    /// Where the extended capabilities begin, and the one of access
    /// control: what it can do at +4, what is switched on at +6.
    pub const EXTENDED: u64 = 0x100;
    pub const ACCESS_CONTROL: u32 = 0x0d;
    pub const CAN: u64 = 4;
    pub const DOES: u64 = 6;
    /// A request is checked to come from behind the port.
    pub const SOURCE: u16 = 1 << 0;
    /// A request that says its address is translated already is
    /// refused: nothing here lets a device translate for itself.
    pub const NO_TRANSLATED: u16 = 1 << 1;
    /// A request for a peer goes up, a completion for a peer goes
    /// up, and so does all else that would turn round below.
    pub const REQUEST_UP: u16 = 1 << 2;
    pub const COMPLETION_UP: u16 = 1 << 3;
    pub const ALL_UP: u16 = 1 << 4;
    /// The most capabilities looked at in either list: more than a
    /// list can hold, and a bound on one that points in a circle.
    pub const MOST: u32 = 512;
    /// In the PCI Express capability, the second device control
    /// register; its bit 5 has a port take the device below it for
    /// one with up to 256 functions (ARI).
    pub const CONTROL_2: u64 = 0x28;
    pub const MANY_FUNCTIONS: u32 = 1 << 5;
    /// The word of the header that holds its layout, in bits 16 to
    /// 23, the bit for "more functions" among them.
    pub const HEADER_WORD: u64 = 0x0c;
    pub const HEADER_BITS: u32 = 0x00ff_0000;
    pub const MORE_FUNCTIONS: u32 = 1 << 23;
    /// The word of a bridge's header with its three bus numbers.
    pub const BUSES_WORD: u64 = 0x18;
    pub const BUSES_BITS: u32 = 0x00ff_ffff;
}

/// The most functions [`groups`] keeps track of.
pub const MOST_FUNCTIONS: usize = 256;

/// One function and the group it is in.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Member {
    /// Its PCI segment.
    pub segment: u16,
    /// Bus, device and function in one number.
    pub number: u16,
    /// The group: the place in the list of the group's first
    /// member. Two functions are in one group if and only if this
    /// is the same.
    pub group: u16,
    /// The number the group is given out under: the groups that may
    /// be given to a driver are numbered from nought with none left
    /// out, in the order of their first members. `None` for a group
    /// that is never given out: the firmware asks, for one of its
    /// functions, that memory be mapped as it is or left
    /// untranslated, and the kernel grants neither (H5-14).
    pub given: Option<u16>,
}

/// What a function is to the ones around it.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
struct Stands {
    /// A bridge: the buses behind it, first and last.
    behind: Option<(u8, u8)>,
    /// Requests from below it pass it only upwards and checked, so
    /// what is below is apart from what is beside: a root port or a
    /// downstream port with access control switched on, or an
    /// upstream port, which only leads to such ports.
    passes: bool,
    /// Its own requests go up and never to another function of its
    /// device.
    alone: bool,
}

/// The functions there are, each in its group: the functions that
/// can reach each other's memory or speak under each other's number
/// without passing an IOMMU, so that one of them is given to a
/// driver only with all of them (hardware layer design §5e, H5-3).
#[derive(Clone, Copy, Debug)]
pub struct Groups {
    members: [Member; MOST_FUNCTIONS],
    count: usize,
    /// How many functions there were beyond [`MOST_FUNCTIONS`]. If
    /// any, nothing is known of what stands between the functions
    /// that are listed and these: every function listed is in one
    /// group.
    pub beyond: u32,
    /// How many bridges say buses behind them that cannot be: none,
    /// their own, or a last before the first. Nothing is behind such
    /// a bridge as far as a request can tell.
    pub odd: u32,
    /// How many groups are given out: their numbers are below this.
    pub given: u16,
    /// How many functions are in groups that are not.
    pub withheld: u32,
}

impl Groups {
    /// Every function, as [`each`] finds them.
    #[must_use]
    pub fn members(&self) -> &[Member] {
        self.members.get(..self.count).unwrap_or(&[])
    }

    /// The group a function is in.
    #[must_use]
    pub fn of(&self, segment: u16, number: u16) -> Option<u16> {
        self.members()
            .iter()
            .find(|m| (m.segment, m.number) == (segment, number))
            .map(|m| m.group)
    }

    /// How many groups there are.
    #[must_use]
    pub fn groups(&self) -> usize {
        (0u16..)
            .zip(self.members())
            .filter(|(place, m)| m.group == *place)
            .count()
    }

    /// Keep back every group whose first member's place `unfit`
    /// names, as the groups the firmware asks memory for are kept
    /// back, and number the others anew from nought with none left
    /// out. For the boot alone, before a number is used.
    pub fn withhold(&mut self, unfit: impl Fn(u16) -> bool) {
        self.given = 0;
        self.withheld = 0;
        for place in (0u16..).take(self.count) {
            let first = self
                .members
                .get(usize::from(place))
                .filter(|m| m.group == place)
                .copied();
            let Some(first) = first else { continue };
            let number = match first.given {
                Some(_) if !unfit(place) => {
                    let number = self.given;
                    self.given = self.given.saturating_add(1);
                    Some(number)
                }
                _ => None,
            };
            for m in self.members.iter_mut().take(self.count) {
                if m.group == place {
                    m.given = number;
                    if number.is_none() {
                        self.withheld = self.withheld.saturating_add(1);
                    }
                }
            }
        }
    }

    /// Put the groups of the members at `a` and `b` together.
    fn join(&mut self, a: usize, b: usize) {
        let group = |at: usize, members: &[Member]| members.get(at).map(|m| m.group);
        let (Some(one), Some(other)) = (group(a, &self.members), group(b, &self.members)) else {
            return;
        };
        let (keep, go) = (one.min(other), one.max(other));
        for m in self.members.iter_mut().take(self.count) {
            if m.group == go {
                m.group = keep;
            }
        }
    }
}

/// Where a capability of this number is in a function's list.
pub(crate) fn capability<C: Config>(config: &C, at: u64, id: u16) -> Option<u64> {
    let word = |o: u64| at.checked_add(o).and_then(|a| config.read16(a));
    if word(apart::STATUS)? & apart::HAS_LIST == 0 {
        return None;
    }
    let mut next = u64::from(word(apart::LIST)? & 0xfc);
    for _ in 0..apart::MOST {
        // The list lies beyond the header and within the first 256
        // bytes.
        if !(0x40..0x100).contains(&next) {
            return None;
        }
        let entry = word(next)?;
        if entry & 0xff == id {
            return at.checked_add(next);
        }
        next = u64::from((entry >> 8) & 0xfc);
    }
    None
}

/// Where an extended capability of this number is.
fn extended<C: Config>(config: &C, at: u64, id: u32) -> Option<u64> {
    let mut next = apart::EXTENDED;
    for _ in 0..apart::MOST {
        if !(apart::EXTENDED..0x1000).contains(&next) || !next.is_multiple_of(4) {
            return None;
        }
        let entry = at.checked_add(next).and_then(|a| config.read32(a))?;
        if entry == 0 || entry == u32::MAX {
            return None;
        }
        if entry & 0xffff == id {
            return at.checked_add(next);
        }
        next = u64::from(entry >> 20);
    }
    None
}

/// What the function is to the ones around it. Where it has access
/// control, what this code relies on is switched on here and read
/// back; a function that does not take it is as one without. With
/// `switch` false nothing is written: what is not on is not on.
fn stands<C: Config>(config: &mut C, f: &Function, switch: bool) -> (Stands, bool) {
    let mut out = Stands::default();
    let mut odd = false;
    let own_bus = f.number >> 8;
    if f.layout == 1 {
        let buses =
            f.at.checked_add(apart::SECONDARY)
                .and_then(|a| config.read16(a));
        if let Some(buses) = buses {
            let (first, last) = (buses & 0xff, buses >> 8);
            if first > own_bus && first <= last {
                out.behind = u8::try_from(first).ok().zip(u8::try_from(last).ok());
            } else {
                odd = true;
            }
        } else {
            odd = true;
        }
    }
    let Some(express) = capability(config, f.at, apart::EXPRESS) else {
        return (out, odd);
    };
    let kind = express
        .checked_add(2)
        .and_then(|a| config.read16(a))
        .map(|flags| (flags >> 4) & 0xf);
    let port = f.layout == 1 && matches!(kind, Some(apart::ROOT_PORT | apart::DOWNSTREAM));
    let control = extended(config, f.at, apart::ACCESS_CONTROL);
    // `must` is what the function has to be able to do; `also` is
    // switched on too where it can.
    let on = |config: &mut C, must: u16, also: u16, needs_all: bool| -> bool {
        let wanted = must | also;
        let Some(control) = control else {
            return false;
        };
        let (Some(can_at), Some(does_at)) = (
            control.checked_add(apart::CAN),
            control.checked_add(apart::DOES),
        ) else {
            return false;
        };
        let Some(can) = config.read16(can_at) else {
            return false;
        };
        if needs_all && can & must != must {
            return false;
        }
        let wanted = wanted & can;
        let Some(does) = config.read16(does_at) else {
            return false;
        };
        if does & wanted != wanted {
            // Looked at again, it is as it was found or it is not.
            if !switch {
                return false;
            }
            config.write16(does_at, does | wanted);
        }
        config
            .read16(does_at)
            .is_some_and(|does| does & wanted == wanted)
    };
    if port {
        // A port must be able to do all of it.
        let all = apart::SOURCE | apart::REQUEST_UP | apart::COMPLETION_UP | apart::ALL_UP;
        out.passes = on(config, all, apart::NO_TRANSLATED, true);
        out.alone = out.passes;
    } else {
        // Any other function: what it cannot redirect it does not
        // do, by the specification of the capability; what it can,
        // must be on. This is the rule of PCI Express and what
        // Linux does too (a bit missing from what a function can do
        // counts as wired on): it is not an oversight to mend.
        out.alone = on(config, apart::REQUEST_UP | apart::COMPLETION_UP, 0, false);
        out.passes = f.layout == 1 && kind == Some(apart::UPSTREAM);
    }
    (out, odd)
}

/// Find the groups. Three things put functions together:
///
/// - the functions of one device, but for those that say their
///   requests never go to each other;
/// - a function and every bridge on the way to it below which
///   requests can turn round or lose their number: a conventional
///   bridge, a bridge to or from conventional PCI, a port without
///   access control;
/// - the functions the firmware's table says speak under one number,
///   and the function of that number.
///
/// An IOMMU's own function is in no group: it is given to nobody.
pub fn groups<C: Config>(config: &mut C, spaces: &ConfigSpaces, iommus: &Iommus) -> Groups {
    let mut out = Groups {
        members: [Member::default(); MOST_FUNCTIONS],
        count: 0,
        beyond: 0,
        odd: 0,
        given: 0,
        withheld: 0,
    };
    let mut around = [Stands::default(); MOST_FUNCTIONS];
    each(config, spaces, |c, f| {
        if is_unit(iommus, &f) {
            return;
        }
        let n = out.count;
        let (Some(member), Some(place), Ok(group)) =
            (out.members.get_mut(n), around.get_mut(n), u16::try_from(n))
        else {
            out.beyond = out.beyond.saturating_add(1);
            return;
        };
        let (stands, odd) = stands(c, &f, true);
        *member = Member {
            segment: f.segment,
            number: f.number,
            group,
            given: None,
        };
        *place = stands;
        out.count = n.saturating_add(1);
        if odd {
            out.odd = out.odd.saturating_add(1);
        }
    });
    let (members, count) = (out.members, out.count);
    let listed = || {
        (0usize..)
            .zip(members.iter().zip(around.iter()))
            .take(count)
    };
    for (a, (one, one_stands)) in listed() {
        for (b, (other, other_stands)) in listed() {
            if a >= b || one.segment != other.segment {
                continue;
            }
            // One device, and either may reach the other.
            let same_device = one.number >> 3 == other.number >> 3;
            if same_device && !(one_stands.alone && other_stands.alone) {
                out.join(a, b);
            }
            // One is a bridge on the way to the other, and what is
            // below it is not apart.
            for (bridge, stands, below) in [(a, one_stands, other), (b, other_stands, one)] {
                let bus = below.number >> 8;
                let on_the_way = stands.behind.is_some_and(|(first, last)| {
                    (u16::from(first)..=u16::from(last)).contains(&bus)
                });
                if on_the_way && !stands.passes {
                    out.join(bridge, if bridge == a { b } else { a });
                }
            }
        }
    }
    for alias in iommus.aliases() {
        let mut first = None;
        for (at, (m, _)) in listed() {
            let named = m.segment == alias.of.segment
                && ((alias.of.first..=alias.of.last).contains(&m.number)
                    || m.number == alias.alias);
            if !named {
                continue;
            }
            match first {
                None => first = Some(at),
                Some(first) => out.join(first, at),
            }
        }
    }
    if out.beyond != 0 {
        for at in 1..out.count {
            out.join(0, at);
        }
    }
    // The numbers the groups are given out under. A function the
    // firmware wants memory mapped for as it is, under its own
    // number or one it also speaks under, keeps its whole group
    // back.
    let named = |m: &Member| {
        iommus.asked().iter().any(|asked| {
            asked.names(m.number)
                || iommus.aliases().iter().any(|alias| {
                    alias.of.segment == m.segment
                        && (alias.of.first..=alias.of.last).contains(&m.number)
                        && asked.names(alias.alias)
                })
        })
    };
    for place in (0u16..).take(out.count) {
        let first = out
            .members
            .get(usize::from(place))
            .is_some_and(|m| m.group == place);
        if !first {
            continue;
        }
        let of_it = |m: &&Member| m.group == place;
        let held = out.members().iter().filter(of_it).any(named);
        let number = if held {
            None
        } else {
            let number = out.given;
            out.given = out.given.saturating_add(1);
            Some(number)
        };
        for m in out.members.iter_mut().take(out.count) {
            if m.group == place {
                m.given = number;
                if held {
                    out.withheld = out.withheld.saturating_add(1);
                }
            }
        }
    }
    // And a group whose path cannot be looked at again when a device
    // of it is attached is not given out either.
    let watched = watches(config, spaces, iommus, &out, |_| {});
    out.withhold(|place| watched.unfit(place));
    out
}

/// The most reads of configuration space one group's path is looked
/// at again with when a device of it is attached. A group that would
/// need more is not given out.
pub const MOST_WATCHED: u16 = 128;

/// One thing read at boot of what stands between a group's devices
/// and the others, to be read again whenever a device of the group
/// is put behind a domain (hardware layer design §5e, H5-14): four
/// bytes of configuration space, and what the bits of `mask` were.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Watch {
    /// The group: for [`watches`] the place of its first member, for
    /// what is kept the number it is given out under.
    pub group: u16,
    /// Where the four bytes are: a multiple of 4.
    pub at: u64,
    /// The bits that count.
    pub mask: u32,
    /// What they were.
    pub value: u32,
}

impl Watch {
    /// The two words one is kept as: the address with the group
    /// above it, and the mask above the value. `None` for a group or
    /// an address there is no room for.
    #[must_use]
    pub fn words(&self) -> Option<[u64; 2]> {
        if self.group >= 1 << 12 || self.at >= 1 << 52 || self.at == 0 {
            return None;
        }
        Some([
            u64::from(self.group) << 52 | self.at,
            u64::from(self.mask) << 32 | u64::from(self.value),
        ])
    }

    /// One from its two words; `None` for words that are none.
    #[must_use]
    pub fn read(words: [u64; 2]) -> Option<Watch> {
        let [first, second] = words;
        let at = first & ((1 << 52) - 1);
        if at == 0 || !at.is_multiple_of(4) {
            return None;
        }
        Some(Watch {
            group: u16::try_from(first >> 52).ok()?,
            at,
            mask: u32::try_from(second >> 32).ok()?,
            value: u32::try_from(second & 0xffff_ffff).ok()?,
        })
    }

    /// Whether what was read at boot is what `now` reads.
    #[must_use]
    pub const fn holds(&self, now: u32) -> bool {
        now & self.mask == self.value & self.mask
    }
}

/// What [`watches`] found for each group, by the place of the
/// group's first member.
#[derive(Clone, Copy, Debug)]
pub struct Watched {
    counts: [u16; MOST_FUNCTIONS],
    unfit: [bool; MOST_FUNCTIONS],
}

impl Watched {
    /// How many reads the group's path takes.
    #[must_use]
    pub fn count(&self, place: u16) -> u16 {
        self.counts.get(usize::from(place)).copied().unwrap_or(0)
    }

    /// Whether the group cannot be given out: its path takes more
    /// than [`MOST_WATCHED`] reads, part of it cannot be read, or a
    /// port on it takes the device below for one of many functions.
    #[must_use]
    pub fn unfit(&self, place: u16) -> bool {
        self.unfit.get(usize::from(place)).copied().unwrap_or(true)
            || self.count(place) > MOST_WATCHED
    }
}

/// Everything that puts a group's devices apart from the others, as
/// it reads now, for every group: `keep` gets each as a [`Watch`]
/// whose group is the place of the group's first member. What is
/// watched for a group:
///
/// - of each of its functions, of each function of the same devices,
///   and of each bridge on the way to one: which function it is, its
///   header's layout with the bit for more functions, a bridge's bus
///   numbers, what its access control has switched on, and that a
///   port does not take the device below it for one of many
///   functions;
/// - that the functions of its devices that are not there are not
///   there;
/// - that nothing is there behind a bridge of the group below which
///   requests turn round, where nothing was.
///
/// A function that appears where one of these says none is, a bridge
/// set up anew, access control switched off: each changes a word
/// that is watched. Nothing is written.
///
/// A function of its own: its lists are on the boot core's stack
/// only while it runs, and not on top of the ones [`groups`] has.
#[inline(never)]
pub fn watches<C: Config>(
    config: &mut C,
    spaces: &ConfigSpaces,
    iommus: &Iommus,
    groups: &Groups,
    mut keep: impl FnMut(Watch),
) -> Watched {
    let mut out = Watched {
        counts: [0; MOST_FUNCTIONS],
        unfit: [false; MOST_FUNCTIONS],
    };
    let unit = |segment: u16, number: u16| {
        iommus
            .units()
            .iter()
            .any(|u| (u.segment, u.function) == (segment, number))
    };
    let mut put =
        |out: &mut Watched, place: u16, at: Option<u64>, mask: u32, value: Option<u32>| {
            let fits = at.filter(|at| at.is_multiple_of(4)).zip(value);
            let Some((at, value)) = fits else {
                if let Some(unfit) = out.unfit.get_mut(usize::from(place)) {
                    *unfit = true;
                }
                return;
            };
            if let Some(count) = out.counts.get_mut(usize::from(place)) {
                *count = count.saturating_add(1);
            }
            keep(Watch {
                group: place,
                at,
                mask,
                value: value & mask,
            });
        };
    each(config, spaces, |c, f| {
        // Only a unit's own function is passed over. A bridge is
        // watched for the groups behind it whether or not its own
        // group is given out (review finding C-H5-29).
        if unit(f.segment, f.number) {
            return;
        }
        let (stands, _) = stands(c, &f, false);
        let behind = |m: &Member| {
            stands.behind.is_some_and(|(first, last)| {
                (u16::from(first)..=u16::from(last)).contains(&(m.number >> 8))
            })
        };
        // The groups this function is watched for: its own, those of
        // the other functions of its device, and those of whatever is
        // behind it.
        let mut done = [false; MOST_FUNCTIONS];
        let mut targets = [0u16; MOST_FUNCTIONS];
        let mut target_count = 0usize;
        for m in groups.members() {
            let near = m.segment == f.segment && (m.number >> 3 == f.number >> 3 || behind(m));
            let fresh = done.get_mut(usize::from(m.group));
            if let (true, Some(fresh)) = (near, fresh) {
                if !*fresh {
                    *fresh = true;
                    if let Some(place) = targets.get_mut(target_count) {
                        *place = m.group;
                        target_count = target_count.saturating_add(1);
                    }
                }
            }
        }
        let targets = targets.get(..target_count).unwrap_or(&[]);
        let read = |c: &C, at: Option<u64>| at.and_then(|at| c.read32(at));
        let header_at = f.at.checked_add(apart::HEADER_WORD);
        let header = read(c, header_at);
        let buses_at = f.at.checked_add(apart::BUSES_WORD);
        let control_at =
            extended(c, f.at, apart::ACCESS_CONTROL).and_then(|a| a.checked_add(apart::CAN));
        let many_at = if f.layout == 1 {
            capability(c, f.at, apart::EXPRESS).and_then(|a| a.checked_add(apart::CONTROL_2))
        } else {
            None
        };
        for place in targets {
            put(&mut out, *place, Some(f.at), u32::MAX, read(c, Some(f.at)));
            put(&mut out, *place, header_at, apart::HEADER_BITS, header);
            if f.layout == 1 {
                put(
                    &mut out,
                    *place,
                    buses_at,
                    apart::BUSES_BITS,
                    read(c, buses_at),
                );
            }
            if control_at.is_some() {
                // What is switched on is the upper half of the word.
                put(
                    &mut out,
                    *place,
                    control_at,
                    0xffff_0000,
                    read(c, control_at),
                );
            }
            if many_at.is_some() {
                let now = read(c, many_at);
                // A port that does: what is below it is not what
                // this code took it for.
                let plain = now.filter(|now| now & apart::MANY_FUNCTIONS == 0);
                put(&mut out, *place, many_at, apart::MANY_FUNCTIONS, plain);
            }
        }
        // The functions of this device that are not there.
        let more = header.is_some_and(|h| h & apart::MORE_FUNCTIONS != 0);
        if f.number & 7 == 0 && more {
            for function in 1..8u16 {
                let number = f.number | function;
                if unit(f.segment, number) || groups.of(f.segment, number).is_some() {
                    continue;
                }
                let at = f.at.checked_add(u64::from(function) << 12);
                for place in targets {
                    put(&mut out, *place, at, 0xffff, read(c, at));
                }
            }
        }
        // Nothing behind a bridge of the group that everything
        // behind is in the group of.
        let own = groups.of(f.segment, f.number);
        if let (Some(own), Some((first, last)), false) = (own, stands.behind, stands.passes) {
            let space = spaces.ranges().iter().find(|s| s.segment == f.segment);
            for bus in first..=last {
                for device in 0..32u8 {
                    let number = u16::from(bus) << 8 | u16::from(device) << 3;
                    if unit(f.segment, number) || groups.of(f.segment, number).is_some() {
                        continue;
                    }
                    let at = space.and_then(|s| s.function(bus, device, 0));
                    put(&mut out, own, at, 0xffff, read(c, at));
                }
            }
        }
    });
    out
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::panic
)]
mod tests {
    extern crate std;
    use super::*;
    use crate::acpi::tests::{
        asking, iommus_with_alias, iommus_with_asked, iommus_with_unit, one_space,
    };
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::vec::Vec;

    const BASE: u64 = 0xe000_0000;

    /// One function: its header's bytes, the size mask of each base
    /// address register, and whether it obeys a write that clears its
    /// bus mastering.
    #[derive(Clone)]
    struct Card {
        bytes: Vec<u8>,
        masks: [u32; 6],
        obeys: bool,
        /// Registers of two bytes beyond the header that take a
        /// write, and the bits of each that do.
        takes: BTreeMap<usize, u16>,
    }

    impl Card {
        fn new(layout: u8, command: u16) -> Card {
            let mut bytes = std::vec![0u8; 0x1000];
            bytes[0..2].copy_from_slice(&0x1234u16.to_le_bytes());
            bytes[4..6].copy_from_slice(&command.to_le_bytes());
            bytes[0x0e] = layout;
            Card {
                bytes,
                masks: [0; 6],
                obeys: true,
                takes: BTreeMap::new(),
            }
        }
        /// A bridge with these buses behind it.
        fn bridge(first: u8, last: u8) -> Card {
            let mut c = Card::new(1, 0);
            c.bytes[0x19] = first;
            c.bytes[0x1a] = last;
            c
        }
        /// A PCI Express function of this kind: 0 an endpoint, 4 a
        /// root port, 5 and 6 a switch's ports, 7 a bridge to PCI.
        fn express(mut self, kind: u8) -> Card {
            self.bytes[0x06] |= 0x10;
            self.bytes[0x34] = 0x40;
            self.bytes[0x40] = 0x10;
            self.bytes[0x42] = kind << 4;
            self
        }
        /// Access control: what it can do, and which of those bits
        /// stay when written.
        fn control(mut self, can: u16, takes: u16) -> Card {
            self.bytes[0x100..0x104].copy_from_slice(&0x0001_000du32.to_le_bytes());
            self.bytes[0x104..0x106].copy_from_slice(&can.to_le_bytes());
            self.takes.insert(0x106, takes);
            self
        }
        /// A register: what it reads, and the bits the device decodes.
        fn bar(mut self, index: usize, value: u32, mask: u32) -> Card {
            self.bytes[0x10 + index * 4..0x14 + index * 4].copy_from_slice(&value.to_le_bytes());
            self.masks[index] = mask;
            self
        }
    }

    /// Configuration space of one segment from bus 0, and every write
    /// that was made to it.
    #[derive(Default)]
    struct Space {
        cards: BTreeMap<u16, Card>,
        writes: RefCell<Vec<(u16, u64, u32)>>,
        /// The command register of each function at each write of one
        /// of its base address registers.
        decoding: Vec<(u16, u16)>,
    }

    impl Space {
        fn place(&self, at: u64) -> Option<(u16, usize)> {
            let offset = at.checked_sub(BASE)?;
            Some((u16::try_from(offset >> 12).ok()?, (offset & 0xfff) as usize))
        }
        fn command(&self, number: u16) -> u16 {
            let c = &self.cards[&number];
            u16::from_le_bytes([c.bytes[4], c.bytes[5]])
        }
    }

    impl Config for Space {
        fn read16(&self, at: u64) -> Option<u16> {
            let (number, o) = self.place(at)?;
            Some(match self.cards.get(&number) {
                Some(c) if o + 2 <= 0x1000 => u16::from_le_bytes([c.bytes[o], c.bytes[o + 1]]),
                Some(_) => 0,
                None => 0xffff,
            })
        }
        fn read32(&self, at: u64) -> Option<u32> {
            let (number, o) = self.place(at)?;
            Some(match self.cards.get(&number) {
                Some(c) if o + 4 <= 0x1000 => {
                    u32::from_le_bytes([c.bytes[o], c.bytes[o + 1], c.bytes[o + 2], c.bytes[o + 3]])
                }
                Some(_) => 0,
                None => u32::MAX,
            })
        }
        fn write16(&mut self, at: u64, value: u16) {
            let Some((number, o)) = self.place(at) else {
                return;
            };
            self.writes
                .borrow_mut()
                .push((number, o as u64, u32::from(value)));
            let Some(c) = self.cards.get_mut(&number) else {
                return;
            };
            if let Some(takes) = c.takes.get(&o) {
                let now = value & takes;
                c.bytes[o..o + 2].copy_from_slice(&now.to_le_bytes());
                return;
            }
            assert_eq!(o, 4, "{o:#x} is written and is no register that takes it");
            let value = if c.obeys {
                value
            } else {
                value | command::MASTER
            };
            c.bytes[4..6].copy_from_slice(&value.to_le_bytes());
        }
        fn write32(&mut self, at: u64, value: u32) {
            let Some((number, o)) = self.place(at) else {
                return;
            };
            self.writes.borrow_mut().push((number, o as u64, value));
            let command = self.cards.get(&number).map(|_| self.command(number));
            let Some(c) = self.cards.get_mut(&number) else {
                return;
            };
            assert!((0x10..0x28).contains(&o) && o % 4 == 0, "{o:#x}");
            self.decoding.push((number, command.unwrap()));
            let index = (o - 0x10) / 4;
            // The bits the device does not decode keep what they
            // were: the kind in the low ones, zeros above.
            let was =
                u32::from_le_bytes([c.bytes[o], c.bytes[o + 1], c.bytes[o + 2], c.bytes[o + 3]]);
            let kept = if c.masks[index] == 0 {
                0
            } else {
                was & !c.masks[index] & 0xf
            };
            let now = (value & c.masks[index]) | kept;
            c.bytes[o..o + 4].copy_from_slice(&now.to_le_bytes());
        }
    }

    fn number(bus: u8, device: u8, function: u8) -> u16 {
        (u16::from(bus) << 8) | (u16::from(device) << 3) | u16::from(function)
    }

    fn found(space: &mut Space) -> Vec<Function> {
        let mut seen = Vec::new();
        each(space, &one_space(BASE, 0, 3), |_, f| seen.push(f));
        seen
    }

    #[test]
    fn configuration_space_is_cut_around_the_pages_that_are_left_out() {
        let cut = |base: u64, bytes: u64, without: &[u64], most: u8| {
            let mut got = Vec::new();
            pieces(base, bytes, without, most, |at, bits| got.push((at, bits)));
            got
        };
        // One bus, the third function's page left out.
        let base = 0xb000_0000u64;
        let got = cut(base, 1 << 20, &[base + 0x2000], 40);
        assert_eq!(
            got,
            [
                (base, 13),
                (base + 0x3000, 12),
                (base + 0x4000, 14),
                (base + 0x8000, 15),
                (base + 0x1_0000, 16),
                (base + 0x2_0000, 17),
                (base + 0x4_0000, 18),
                (base + 0x8_0000, 19),
            ]
        );
        // Every piece is a power of two at a multiple of itself, none
        // holds a page left out, none overlaps, and together they
        // are everything else.
        for (base, bytes, without, most) in [
            (0x1000u64, 0x7000u64, &[0x3000u64, 0x4000][..], 40u8),
            (0xe000_0000, 256 << 20, &[0xe000_2000, 0xe00d_0000][..], 40),
            (0xe000_0000, 256 << 20, &[][..], 21),
            (0x3000, 0x1000, &[0x3000][..], 40),
            (0x3000, 0x2000, &[0x9000][..], 12),
        ] {
            let got = cut(base, bytes, without, most);
            let mut at = base;
            let mut pages = 0;
            for (piece, bits) in got {
                let size = 1u64 << bits;
                assert!((12..=most).contains(&bits));
                assert_eq!(piece % size, 0);
                assert!(piece >= at, "{piece:#x} after {at:#x}");
                // What lies between two pieces is left out, every page.
                for skipped in (at..piece).step_by(4096) {
                    assert!(without.contains(&skipped), "{skipped:#x}");
                }
                assert!(!without.iter().any(|w| (piece..piece + size).contains(w)));
                at = piece + size;
                pages += size / 4096;
            }
            for skipped in (at..base + bytes).step_by(4096) {
                assert!(without.contains(&skipped), "{skipped:#x}");
            }
            assert!(at <= base + bytes);
            let left = without
                .iter()
                .filter(|w| (base..base + bytes).contains(w))
                .count() as u64;
            assert_eq!(pages + left, bytes / 4096);
        }
        // The largest piece is as large as it may be and no larger.
        assert!(cut(0xe000_0000, 256 << 20, &[], 21)
            .iter()
            .all(|p| p.1 == 21));
        // Not whole pages, or past the end of all addresses: nothing.
        assert_eq!(cut(0x1800, 0x1000, &[], 40), []);
        assert_eq!(cut(0x1000, 0x1800, &[], 40), []);
        assert_eq!(cut(u64::MAX - 0xfff, 0x2000, &[], 40), []);
    }

    #[test]
    fn the_functions_that_are_there_are_found_and_no_others() {
        let mut space = Space::default();
        // A device with one function; one with three, the second
        // missing; a bridge; a device with no first function, whose
        // others are therefore not looked at; one on the last bus.
        space.cards.insert(number(0, 0, 0), Card::new(0, 0));
        space.cards.insert(number(0, 0, 1), Card::new(0, 0));
        space.cards.insert(number(0, 2, 0), Card::new(0x80, 0));
        space.cards.insert(number(0, 2, 2), Card::new(0x80, 0));
        space.cards.insert(number(0, 3, 0), Card::new(1, 0));
        space.cards.insert(number(1, 4, 1), Card::new(0, 0));
        space.cards.insert(number(3, 31, 0), Card::new(0x7f, 0));
        // Beyond the buses the table lists.
        space.cards.insert(number(4, 0, 0), Card::new(0, 0));
        let seen = found(&mut space);
        let numbers: Vec<u16> = seen.iter().map(|f| f.number).collect();
        assert_eq!(
            numbers,
            [
                number(0, 0, 0),
                number(0, 2, 0),
                number(0, 2, 2),
                number(0, 3, 0),
                number(3, 31, 0)
            ]
        );
        let layouts: Vec<u8> = seen.iter().map(|f| f.layout).collect();
        assert_eq!(layouts, [0, 0, 0, 1, 0x7f]);
        assert_eq!(seen[3].at, BASE + (u64::from(number(0, 3, 0)) << 12));
        assert!(seen.iter().all(|f| f.segment == 0));
        assert!(space.writes.borrow().is_empty());
    }

    #[test]
    fn every_function_loses_its_right_to_write_to_memory_but_the_iommu() {
        let unit = number(0, 0, 2);
        let mut space = Space::default();
        space.cards.insert(number(0, 0, 0), Card::new(0x80, 0x0007));
        space.cards.insert(number(0, 0, 1), Card::new(0x80, 0x0003));
        space.cards.insert(unit, Card::new(0x80, 0x0004));
        space.cards.insert(number(0, 1, 0), Card::new(1, 0x0146));
        let spaces = one_space(BASE, 0, 0);
        let iommus = iommus_with_unit(0, unit);
        assert_eq!(
            all_quiet(&mut space, &spaces, &iommus),
            Err((0, number(0, 0, 0)))
        );
        assert!(space.writes.borrow().is_empty());
        let quieted = quiet(&mut space, &spaces, Some(&iommus));
        assert_eq!(
            quieted,
            Quieted {
                functions: 3,
                cleared: 2,
                deaf: None
            }
        );
        // Nothing but that bit changed, the bridge's included; the
        // function that had it clear was not written; the IOMMU's own
        // was not touched.
        assert_eq!(space.command(number(0, 0, 0)), 0x0003);
        assert_eq!(space.command(number(0, 0, 1)), 0x0003);
        assert_eq!(space.command(number(0, 1, 0)), 0x0142);
        assert_eq!(space.command(unit), 0x0004);
        assert_eq!(
            *space.writes.borrow(),
            [(number(0, 0, 0), 4, 0x0003), (number(0, 1, 0), 4, 0x0142)]
        );
        assert_eq!(all_quiet(&mut space, &spaces, &iommus), Ok(3));
    }

    #[test]
    fn a_function_that_keeps_the_bit_is_named() {
        let mut space = Space::default();
        space.cards.insert(number(0, 0, 0), Card::new(0, 0x0004));
        let mut deaf = Card::new(0, 0x0006);
        deaf.obeys = false;
        space.cards.insert(number(0, 5, 0), deaf);
        space.cards.insert(number(0, 6, 0), Card::new(0, 0x0004));
        let spaces = one_space(BASE, 0, 0);
        let iommus = iommus_with_unit(0, number(0, 31, 7));
        let quieted = quiet(&mut space, &spaces, Some(&iommus));
        assert_eq!(
            quieted,
            Quieted {
                functions: 3,
                cleared: 3,
                deaf: Some((0, number(0, 5, 0)))
            }
        );
        assert_eq!(
            all_quiet(&mut space, &spaces, &iommus),
            Err((0, number(0, 5, 0)))
        );
    }

    fn function(space: &mut Space, which: u16) -> Function {
        found(space)
            .into_iter()
            .find(|f| f.number == which)
            .unwrap()
    }

    #[test]
    fn the_ranges_of_a_function_are_read_with_its_decoding_off_and_everything_set_back() {
        let which = number(0, 1, 0);
        let mut space = Space::default();
        let card = Card::new(0, 0x0003)
            // 16 KiB at 0xfebc_0000, 32-bit.
            .bar(0, 0xfebc_0000, 0xffff_c000)
            // I/O ports.
            .bar(1, 0x0000_c001, 0xffff_ffe0)
            // 1 MiB at 0x8_0000_0000, 64-bit, prefetchable.
            .bar(2, 0x0000_000c, 0xfff0_0000)
            .bar(3, 0x0000_0008, 0xffff_ffff)
            // Nothing behind register 4; 4 KiB at 0xfe00_1000.
            .bar(5, 0xfe00_1000, 0xffff_f000);
        space.cards.insert(which, card.clone());
        let f = function(&mut space, which);
        let got = bars(&mut space, &f);
        assert_eq!(
            got.ranges(),
            [
                Bar {
                    index: 0,
                    base: 0xfebc_0000,
                    bits: 14
                },
                Bar {
                    index: 2,
                    base: 0x8_0000_0000,
                    bits: 20
                },
                Bar {
                    index: 5,
                    base: 0xfe00_1000,
                    bits: 12
                }
            ]
        );
        assert_eq!(got.left_out, 0);
        // Every register and the command are as they were.
        assert_eq!(space.cards[&which].bytes, card.bytes);
        // While any register was written the function answered
        // nowhere and could start nothing.
        assert!(!space.decoding.is_empty());
        for (number, command) in &space.decoding {
            assert_eq!((*number, *command), (which, 0));
        }
        // The expansion ROM's register (0x30) was not written.
        assert!(space.writes.borrow().iter().all(|(_, o, _)| *o != 0x30));
    }

    #[test]
    fn a_bridge_has_two_registers_and_other_layouts_none() {
        let mut space = Space::default();
        let bridge = Card::new(1, 0)
            .bar(0, 0xfd00_0000, 0xffff_0000)
            // Bytes that are bus numbers in a bridge, not a register.
            .bar(2, 0x0001_0100, 0xffff_ffff);
        space.cards.insert(number(0, 1, 0), bridge);
        space.cards.insert(
            number(0, 2, 0),
            Card::new(2, 0).bar(0, 0xfd10_0000, 0xffff_f000),
        );
        let f = function(&mut space, number(0, 1, 0));
        let got = bars(&mut space, &f);
        assert_eq!(
            got.ranges(),
            [Bar {
                index: 0,
                base: 0xfd00_0000,
                bits: 16
            }]
        );
        let writes = space.writes.borrow().len();
        let f = function(&mut space, number(0, 2, 0));
        assert_eq!(bars(&mut space, &f), Bars::default());
        assert_eq!(space.writes.borrow().len(), writes);
    }

    #[test]
    fn a_register_that_says_nonsense_is_left_out_and_not_believed() {
        let which = number(0, 1, 0);
        /// A register: its number, what it reads, what it decodes.
        type Register = (usize, u32, u32);
        let cases: [(&str, [Register; 2]); 7] = [
            (
                "smaller than a page",
                [(0, 0xfe00_0100, 0xffff_ff00), (1, 0, 0)],
            ),
            (
                "no address given",
                [(0, 0x0000_0000, 0xffff_f000), (1, 0, 0)],
            ),
            (
                "a kind that is reserved",
                [(0, 0xfe00_0002, 0xffff_f000), (1, 0, 0)],
            ),
            (
                "another reserved kind",
                [(0, 0xfe00_0006, 0xffff_f000), (1, 0, 0)],
            ),
            (
                "a size with a gap",
                [(0, 0xfe00_0000, 0xff0f_f000), (1, 0, 0)],
            ),
            (
                "past the end of all addresses",
                [(0, 0xffff_f004, 0xffff_e000), (1, 0xffff_ffff, 0xffff_ffff)],
            ),
            (
                "an address that does not fit its size",
                [(0, 0xfe00_1000, 0xffff_e000), (1, 0, 0)],
            ),
        ];
        for (what, registers) in cases {
            let mut space = Space::default();
            let mut card = Card::new(0, 0x0002);
            for (index, value, mask) in registers {
                card = card.bar(index, value, mask);
            }
            // The mock keeps what a register read; a real one would
            // not hold address bits it does not decode, which is the
            // point of one case here.
            space.cards.insert(which, card.clone());
            let f = function(&mut space, which);
            let got = bars(&mut space, &f);
            assert_eq!((got.count, got.left_out), (0, 1), "{what}");
            assert_eq!(space.command(which), 0x0002, "{what}");
        }
        // The second half of a 64-bit pair that is not there: the last
        // register cannot begin one.
        let mut space = Space::default();
        space
            .cards
            .insert(which, Card::new(0, 0).bar(5, 0xfe00_0004, 0xffff_f000));
        let f = function(&mut space, which);
        let got = bars(&mut space, &f);
        assert_eq!((got.count, got.left_out), (0, 1));
    }

    /// The groups as sets of numbers, lowest first.
    fn grouped(space: &mut Space, iommus: &Iommus) -> (Vec<Vec<u16>>, Groups) {
        let g = groups(space, &one_space(BASE, 0, 3), iommus);
        let mut sets: BTreeMap<u16, Vec<u16>> = BTreeMap::new();
        for m in g.members() {
            sets.entry(m.group).or_default().push(m.number);
        }
        assert_eq!(sets.len(), g.groups());
        for (lead, set) in &sets {
            assert_eq!(g.members()[usize::from(*lead)].number, set[0]);
            assert!(set.iter().all(|n| g.of(0, *n) == Some(*lead)));
        }
        // The numbers the groups are given out under: one for a
        // group, each number below their count is a group's and no
        // other is, in the order of the groups; the functions of a
        // group with none are counted (review finding C-H5-22).
        let mut numbers = Vec::new();
        let mut held = 0;
        for lead in sets.keys() {
            let of: Vec<_> = g.members().iter().filter(|m| m.group == *lead).collect();
            assert!(of.iter().all(|m| m.given == of[0].given), "{of:?}");
            match of[0].given {
                Some(number) => numbers.push(number),
                None => held += of.len() as u32,
            }
        }
        assert_eq!(numbers, (0..g.given).collect::<Vec<_>>());
        assert_eq!(held, g.withheld);
        (sets.into_values().collect(), g)
    }

    const ALL: u16 = 0x1d;
    const NOWHERE: u16 = 0x7f00;

    /// On one bus: a device of one function is alone; the functions
    /// of one device are together unless each says its requests go
    /// up, and says so after it was asked to.
    #[test]
    fn the_functions_of_a_device_are_one_group_unless_each_stands_alone() {
        let mut space = Space::default();
        let none = iommus_with_unit(0, NOWHERE);
        space.cards.insert(number(0, 1, 0), Card::new(0, 0));
        // Two functions and no word about each other.
        space.cards.insert(number(0, 2, 0), Card::new(0x80, 0));
        space.cards.insert(number(0, 2, 1), Card::new(0, 0));
        // Two that redirect what they can, one that can do nothing
        // of the kind and so does none of it.
        space.cards.insert(
            number(0, 3, 0),
            Card::new(0x80, 0).express(0).control(0xc, 0xc),
        );
        space.cards.insert(
            number(0, 3, 1),
            Card::new(0, 0).express(0).control(0xc, 0xc),
        );
        space
            .cards
            .insert(number(0, 3, 2), Card::new(0, 0).express(0).control(0, 0));
        // One of two does not take the write: both are together.
        space.cards.insert(
            number(0, 4, 0),
            Card::new(0x80, 0).express(0).control(0xc, 0xc),
        );
        space.cards.insert(
            number(0, 4, 1),
            Card::new(0, 0).express(0).control(0xc, 0x4),
        );
        let (sets, g) = grouped(&mut space, &none);
        assert_eq!(
            sets,
            [
                std::vec![number(0, 1, 0)],
                std::vec![number(0, 2, 0), number(0, 2, 1)],
                std::vec![number(0, 3, 0)],
                std::vec![number(0, 3, 1)],
                std::vec![number(0, 3, 2)],
                std::vec![number(0, 4, 0), number(0, 4, 1)],
            ]
        );
        assert_eq!((g.beyond, g.odd), (0, 0));
        // What was written: the control register only, with what
        // the function can do and nothing more, and not where there
        // is nothing to switch on.
        let writes = space.writes.borrow().clone();
        assert_eq!(
            writes,
            [
                (number(0, 3, 0), 0x106, 0xc),
                (number(0, 3, 1), 0x106, 0xc),
                (number(0, 4, 0), 0x106, 0xc),
                (number(0, 4, 1), 0x106, 0xc),
            ]
        );
        // Found again with everything on already: nothing is written.
        space.writes.borrow_mut().clear();
        let (again, _) = grouped(&mut space, &none);
        assert_eq!(again, sets);
        assert_eq!(
            space.writes.borrow().len(),
            1,
            "the one that never takes it"
        );
    }

    /// Below a port: apart from the rest only if the port checks and
    /// sends everything up. A port that cannot do all of it, a
    /// conventional bridge and a bridge to conventional PCI are one
    /// group with all that is behind them; a switch's upstream port
    /// only leads to its downstream ports.
    #[test]
    fn what_is_behind_a_bridge_is_apart_only_below_a_port_with_access_control() {
        let mut space = Space::default();
        let none = iommus_with_unit(0, NOWHERE);
        // A root port that does all of it, an endpoint below.
        space.cards.insert(
            number(0, 1, 0),
            Card::bridge(1, 1).express(4).control(ALL, ALL),
        );
        space
            .cards
            .insert(number(1, 0, 0), Card::new(0, 0).express(0));
        // A root port that cannot check where a request comes from.
        space.cards.insert(
            number(0, 2, 0),
            Card::bridge(2, 2).express(4).control(0x1c, 0x1c),
        );
        space
            .cards
            .insert(number(2, 0, 0), Card::new(0, 0).express(0));
        // A conventional bridge with two devices behind it.
        space.cards.insert(number(0, 3, 0), Card::bridge(3, 3));
        space.cards.insert(number(3, 0, 0), Card::new(0, 0));
        space.cards.insert(number(3, 1, 0), Card::new(0, 0));
        let (sets, g) = grouped(&mut space, &none);
        assert_eq!(
            sets,
            [
                std::vec![number(0, 1, 0)],
                std::vec![number(0, 2, 0), number(2, 0, 0)],
                std::vec![number(0, 3, 0), number(3, 0, 0), number(3, 1, 0)],
                std::vec![number(1, 0, 0)],
            ]
        );
        assert_eq!(g.odd, 0);
        // The port that can was switched on, the one that cannot was
        // not written.
        assert_eq!(
            space.writes.borrow().clone(),
            [(number(0, 1, 0), 0x106, u32::from(ALL))]
        );
        // A port that can also refuse requests that say they are
        // translated already has that switched on with the rest; one
        // that does not take that bit is no port that passes.
        for (takes, passes) in [(ALL | 2, true), (ALL, false)] {
            let mut space = Space::default();
            space.cards.insert(
                number(0, 1, 0),
                Card::bridge(1, 1).express(4).control(ALL | 2, takes),
            );
            space.cards.insert(number(1, 0, 0), Card::new(0, 0));
            let (sets, _) = grouped(&mut space, &none);
            assert_eq!(sets.len() == 2, passes);
            assert_eq!(
                space.writes.borrow().first(),
                Some(&(number(0, 1, 0), 0x106, u32::from(ALL | 2)))
            );
        }

        // A switch below a root port: upstream port at bus 1, two
        // downstream ports on bus 2, one with access control and one
        // without, an endpoint below each.
        let mut space = Space::default();
        space.cards.insert(
            number(0, 1, 0),
            Card::bridge(1, 3).express(4).control(ALL, ALL),
        );
        space
            .cards
            .insert(number(1, 0, 0), Card::bridge(2, 3).express(5));
        space.cards.insert(
            number(2, 0, 0),
            Card::bridge(3, 3).express(6).control(ALL, ALL),
        );
        space
            .cards
            .insert(number(3, 0, 0), Card::new(0, 0).express(0));
        let (sets, _) = grouped(&mut space, &none);
        assert_eq!(sets.len(), 4, "{sets:x?}");
        // The same switch with a downstream port that does not take
        // the write: the port and what is behind it are one group,
        // and the rest stays apart.
        {
            let port = space.cards.get_mut(&number(2, 0, 0)).unwrap();
            port.takes.insert(0x106, 0xc);
            port.bytes[0x106] = 0;
        }
        let (sets, _) = grouped(&mut space, &none);
        assert_eq!(
            sets,
            [
                std::vec![number(0, 1, 0)],
                std::vec![number(1, 0, 0)],
                std::vec![number(2, 0, 0), number(3, 0, 0)],
            ]
        );
        // And with the root port itself without it: everything.
        space
            .cards
            .insert(number(0, 1, 0), Card::bridge(1, 3).express(4));
        let (sets, _) = grouped(&mut space, &none);
        assert_eq!(sets.len(), 1);
        // A bridge to conventional PCI is no port, whatever it says
        // of access control.
        let mut space = Space::default();
        space.cards.insert(
            number(0, 1, 0),
            Card::bridge(1, 1).express(7).control(ALL, ALL),
        );
        space.cards.insert(number(1, 0, 0), Card::new(0, 0));
        let (sets, _) = grouped(&mut space, &none);
        assert_eq!(sets.len(), 1);
    }

    /// Functions that speak under one number are one group with the
    /// function of that number; the IOMMU's own function is in none.
    #[test]
    fn functions_under_one_number_are_one_group_and_the_iommu_is_in_none() {
        let mut space = Space::default();
        for device in 1..=4 {
            space.cards.insert(number(0, device, 0), Card::new(0, 0));
        }
        // The IOMMU's function is the third of a device whose first
        // has no word about its peers.
        space.cards.insert(number(0, 0, 0), Card::new(0x80, 0));
        space.cards.insert(number(0, 0, 2), Card::new(0, 0));
        let aliased = iommus_with_alias(
            0,
            number(0, 0, 2),
            (number(0, 2, 0), number(0, 3, 0)),
            number(0, 4, 0),
        );
        let (sets, g) = grouped(&mut space, &aliased);
        assert_eq!(
            sets,
            [
                std::vec![number(0, 0, 0)],
                std::vec![number(0, 1, 0)],
                std::vec![number(0, 2, 0), number(0, 3, 0), number(0, 4, 0)],
            ]
        );
        assert_eq!(found(&mut space).len(), g.members().len() + 1);
        assert_eq!(g.of(0, number(0, 0, 2)), None);
        assert_eq!(g.of(1, number(0, 1, 0)), None);
    }

    /// A group with a function the firmware wants memory mapped for
    /// as it is has no number to be given out under, whichever way
    /// the firmware names the function: by its number, in a range,
    /// with every device, or by a number it also speaks under. The
    /// other groups are numbered as if it were not there.
    #[test]
    fn a_group_the_firmware_wants_memory_mapped_for_is_not_given_out() {
        let space = || {
            let mut space = Space::default();
            // Device 1 has two functions that are one group.
            space.cards.insert(number(0, 1, 0), Card::new(0x80, 0));
            space.cards.insert(number(0, 1, 1), Card::new(0, 0));
            for device in 2..=4 {
                space.cards.insert(number(0, device, 0), Card::new(0, 0));
            }
            space
        };
        let given = |iommus: &Iommus| {
            let (_, g) = grouped(&mut space(), iommus);
            let numbers: Vec<_> = g.members().iter().map(|m| m.given).collect();
            (numbers, g.given, g.withheld)
        };
        let asked = |blocks: &[(u8, u16, u16)]| iommus_with_asked(0, NOWHERE, blocks);
        // Nothing asked: four groups, numbered in their order.
        assert_eq!(
            given(&asked(&[])),
            (std::vec![Some(0), Some(0), Some(1), Some(2), Some(3)], 4, 0)
        );
        // One function of the two: both are kept back, and the
        // numbers close up.
        assert_eq!(
            given(&asked(&[(0x21, number(0, 1, 1), 0)])),
            (std::vec![None, None, Some(0), Some(1), Some(2)], 3, 2)
        );
        // A range, and a single one beside it.
        assert_eq!(
            given(&asked(&[
                (0x22, number(0, 2, 0), number(0, 3, 7)),
                (0x21, number(0, 4, 0), 0)
            ])),
            (std::vec![Some(0), Some(0), None, None, None], 1, 3)
        );
        // Every device, and a kind of block that is not known: none.
        for kind in [0x20, 0x23] {
            assert_eq!(
                given(&asked(&[(kind, 0, 0)])),
                (std::vec![None; 5], 0, 5),
                "{kind:#x}"
            );
        }
        // A number that functions also speak under, which is no
        // function's own: the ones that speak under it.
        let under = iommus_with_alias(
            0,
            NOWHERE,
            (number(0, 3, 0), number(0, 4, 0)),
            number(0, 9, 0),
        );
        assert_eq!(given(&under).1, 3);
        assert_eq!(
            given(&asking(under, &[(0x21, number(0, 9, 0), 0)])),
            (std::vec![Some(0), Some(0), Some(1), None, None], 2, 2)
        );
    }

    /// The groups of `space`, and what is watched of each group's
    /// path, by the number of the group's first function.
    fn watched(space: &mut Space) -> (Groups, BTreeMap<u16, Vec<Watch>>) {
        let none = iommus_with_unit(0, NOWHERE);
        let spaces = one_space(BASE, 0, 15);
        let g = groups(space, &spaces, &none);
        let mut kept: BTreeMap<u16, Vec<Watch>> = BTreeMap::new();
        let before = space.writes.borrow().len();
        let found = watches(space, &spaces, &none, &g, |w| {
            let lead = g.members()[usize::from(w.group)].number;
            kept.entry(lead).or_default().push(w);
        });
        assert_eq!(space.writes.borrow().len(), before, "nothing is written");
        for (place, m) in g.members().iter().enumerate() {
            if usize::from(m.group) == place {
                let count = kept.get(&m.number).map_or(0, Vec::len);
                assert_eq!(usize::from(found.count(m.group)), count);
                // A group is given out only if its path can be
                // looked at again.
                assert!(m.given.is_none() || !found.unfit(m.group), "{m:?}");
            }
        }
        (g, kept)
    }

    /// Whether everything watched for the group reads as it did.
    fn stands_now(space: &Space, kept: &BTreeMap<u16, Vec<Watch>>, lead: u16) -> bool {
        kept[&lead].iter().all(|w| {
            assert!(w.at % 4 == 0 && w.words().and_then(Watch::read) == Some(*w));
            w.holds(space.read32(w.at).unwrap())
        })
    }

    /// A port that keeps what is below it apart with an endpoint
    /// below, a port that does not, a conventional bridge with two
    /// devices behind, and a device of two functions.
    fn machine_with_paths() -> Space {
        let mut space = Space::default();
        space.cards.insert(
            number(0, 1, 0),
            Card::bridge(1, 1).express(4).control(ALL, ALL),
        );
        space
            .cards
            .insert(number(1, 0, 0), Card::new(0, 0).express(0));
        space.cards.insert(
            number(0, 2, 0),
            Card::bridge(2, 2).express(4).control(0x1c, 0x1c),
        );
        space
            .cards
            .insert(number(2, 0, 0), Card::new(0, 0).express(0));
        space.cards.insert(number(0, 3, 0), Card::bridge(3, 3));
        space.cards.insert(number(3, 0, 0), Card::new(0, 0));
        space.cards.insert(number(3, 1, 0), Card::new(0, 0));
        space.cards.insert(number(0, 4, 0), Card::new(0x80, 0));
        space.cards.insert(number(0, 4, 1), Card::new(0x80, 0));
        space
    }

    /// What stands between a group's devices and the others is read
    /// again word by word, and every change that would have made the
    /// groups other than they are changes a word of the group it
    /// matters to, and of no group it does not (hardware layer design
    /// H5-14, review finding C-H5-9).
    #[test]
    fn a_groups_path_is_read_again_and_any_change_of_it_is_seen() {
        let (port, below) = (number(0, 1, 0), number(1, 0, 0));
        let (weak, bridge, pair) = (number(0, 2, 0), number(0, 3, 0), number(0, 4, 0));
        let leads = [port, weak, bridge, pair, below];
        let mut space = machine_with_paths();
        let (g, kept) = watched(&mut space);
        assert_eq!(kept.keys().copied().collect::<Vec<_>>(), {
            let mut sorted = leads;
            sorted.sort_unstable();
            sorted
        });
        assert_eq!((g.given, g.withheld), (5, 0));
        for lead in leads {
            assert!(stands_now(&space, &kept, lead), "{lead:#x}");
        }
        // How many words each takes: the endpoint below the port its
        // own two and the port's five; the port its five; the weak
        // port's group the port's five, the endpoint's two and the 31
        // places on its bus where nothing is; the bridge's group its
        // three, two each for the two devices and 30 empty places;
        // the pair two each and six functions that are not there.
        let counts: Vec<usize> = leads.iter().map(|l| kept[l].len()).collect();
        assert_eq!(counts, [5, 5 + 2 + 31, 3 + 4 + 30, 4 + 6, 2 + 5]);

        // Each change, and the groups whose path no longer stands.
        type Change = fn(&mut Space);
        let cases: [(&str, Change, &[u16]); 12] = [
            (
                "another device in the endpoint's place",
                |s| s.cards.get_mut(&number(1, 0, 0)).unwrap().bytes[2] = 0x77,
                &[below],
            ),
            (
                "the endpoint says it has more functions",
                |s| s.cards.get_mut(&number(1, 0, 0)).unwrap().bytes[0x0e] = 0x80,
                &[below],
            ),
            (
                "the port's access control is off",
                |s| s.cards.get_mut(&number(0, 1, 0)).unwrap().bytes[0x106] = 0,
                &[port, below],
            ),
            (
                "the port no longer refuses translated requests' kin",
                |s| s.cards.get_mut(&number(0, 1, 0)).unwrap().bytes[0x106] = 0x1c,
                &[port, below],
            ),
            (
                "the port leads to other buses",
                |s| s.cards.get_mut(&number(0, 1, 0)).unwrap().bytes[0x1a] = 2,
                &[port, below],
            ),
            (
                "the port takes what is below for many functions",
                |s| s.cards.get_mut(&number(0, 1, 0)).unwrap().bytes[0x40 + 0x28] = 0x20,
                &[port, below],
            ),
            (
                "the port is another",
                |s| s.cards.get_mut(&number(0, 1, 0)).unwrap().bytes[0] = 0x35,
                &[port, below],
            ),
            (
                "a third function of the pair's device appears",
                |s| {
                    s.cards.insert(number(0, 4, 5), Card::new(0, 0));
                },
                &[pair],
            ),
            (
                "one of the pair is gone",
                |s| {
                    s.cards.remove(&number(0, 4, 1));
                },
                &[pair],
            ),
            (
                "a device appears behind the bridge",
                |s| {
                    s.cards.insert(number(3, 31, 0), Card::new(0, 0));
                },
                &[bridge],
            ),
            (
                "a second device appears below the weak port",
                |s| {
                    s.cards.insert(number(2, 1, 0), Card::new(0, 0));
                },
                &[weak],
            ),
            (
                "a device appears on the first bus, beside them all",
                |s| {
                    s.cards.insert(number(0, 9, 0), Card::new(0, 0));
                },
                &[],
            ),
        ];
        for (what, change, broken) in cases {
            let mut changed = machine_with_paths();
            let (_, kept) = watched(&mut changed);
            change(&mut changed);
            for lead in leads {
                assert_eq!(
                    stands_now(&changed, &kept, lead),
                    !broken.contains(&lead),
                    "{what}: {lead:#x}"
                );
            }
        }
    }

    /// Every bridge above a group is watched for it, member or not
    /// and however far up: a port that keeps what is below it apart
    /// is where a group ends, so it is no member, and it is what the
    /// group relies on (review finding C-H5-28). Here an endpoint is
    /// three bridges down: a root port, and a switch's two ports.
    #[test]
    fn every_bridge_above_a_group_is_watched_for_it_however_far_up() {
        let (root, up, down, end) = (
            number(0, 5, 0),
            number(4, 0, 0),
            number(5, 0, 0),
            number(6, 0, 0),
        );
        let machine = || {
            let mut space = Space::default();
            space
                .cards
                .insert(root, Card::bridge(4, 6).express(4).control(ALL, ALL));
            space.cards.insert(up, Card::bridge(5, 6).express(5));
            space
                .cards
                .insert(down, Card::bridge(6, 6).express(6).control(ALL, ALL));
            space.cards.insert(end, Card::new(0, 0).express(0));
            space
        };
        let mut space = machine();
        let (g, kept) = watched(&mut space);
        let group = |n: u16| g.of(0, n).unwrap();
        assert_ne!(group(end), group(down));
        assert_ne!(group(end), group(root));
        assert!(stands_now(&space, &kept, end));
        // Of each bridge above: who it is, its header, its buses, and
        // for a port what it has switched on and whether it takes
        // what is below for many functions.
        for above in [root, up, down] {
            let at = one_space(BASE, 0, 15).ranges()[0]
                .function((above >> 8) as u8, (above >> 3 & 31) as u8, 0)
                .unwrap();
            let words: Vec<u64> = kept[&end]
                .iter()
                .map(|w| w.at)
                .filter(|w| (at..at + 4096).contains(w))
                .collect();
            let mut expected = Vec::from([at, at + 0x0c, at + 0x18]);
            if above != up {
                expected.push(at + 0x104);
            }
            expected.push(at + 0x40 + 0x28);
            assert_eq!(words, expected, "{above:#x}");
        }
        type Change = fn(&mut Space);
        let cases: [(&str, Change); 7] = [
            ("the root port no longer checks who sends", |s| {
                s.cards.get_mut(&number(0, 5, 0)).unwrap().bytes[0x106] = 0x1c;
            }),
            ("the root port no longer sends requests up", |s| {
                s.cards.get_mut(&number(0, 5, 0)).unwrap().bytes[0x106] = 0x19;
            }),
            ("the root port's buses are numbered anew", |s| {
                s.cards.get_mut(&number(0, 5, 0)).unwrap().bytes[0x19] = 3;
            }),
            ("the switch's upper port is on another bus", |s| {
                s.cards.get_mut(&number(4, 0, 0)).unwrap().bytes[0x18] = 3;
            }),
            ("the switch's upper port is another", |s| {
                s.cards.get_mut(&number(4, 0, 0)).unwrap().bytes[2] = 0x55;
            }),
            ("the switch's upper port takes many functions below", |s| {
                s.cards.get_mut(&number(4, 0, 0)).unwrap().bytes[0x40 + 0x28] = 0x20;
            }),
            ("the lower port's access control is off", |s| {
                s.cards.get_mut(&number(5, 0, 0)).unwrap().bytes[0x106] = 0;
            }),
        ];
        for (what, change) in cases {
            let mut changed = machine();
            let (_, kept) = watched(&mut changed);
            change(&mut changed);
            assert!(!stands_now(&changed, &kept, end), "{what}");
        }
    }

    /// A bridge whose own group is kept back is still watched for
    /// the groups behind it that are given out (review finding
    /// C-H5-29): here a root port the firmware wants memory mapped
    /// for, with an endpoint below.
    #[test]
    fn a_bridge_that_is_kept_back_is_still_watched_for_what_is_behind_it() {
        let (root, end) = (number(0, 5, 0), number(4, 0, 0));
        let mut space = Space::default();
        space
            .cards
            .insert(root, Card::bridge(4, 4).express(4).control(ALL, ALL));
        space.cards.insert(end, Card::new(0, 0).express(0));
        let asked = iommus_with_asked(0, NOWHERE, &[(0x21, root, 0)]);
        let spaces = one_space(BASE, 0, 15);
        let g = groups(&mut space, &spaces, &asked);
        let given = |n: u16| g.members().iter().find(|m| m.number == n).unwrap().given;
        assert_eq!((given(root), given(end)), (None, Some(0)));
        let group = g.of(0, end).unwrap();
        let at = spaces.ranges()[0].function(0, 5, 0).unwrap();
        let mut above = Vec::new();
        watches(&mut space, &spaces, &asked, &g, |w| {
            if w.group == group && (at..at + 4096).contains(&w.at) {
                above.push(w);
            }
        });
        let words: Vec<u64> = above.iter().map(|w| w.at).collect();
        assert_eq!(
            words,
            [at, at + 0x0c, at + 0x18, at + 0x104, at + 0x40 + 0x28]
        );
        // And a change of the port is a change of the endpoint's path.
        space.cards.get_mut(&root).unwrap().bytes[0x106] = 0;
        assert!(above.iter().any(|w| !w.holds(space.read32(w.at).unwrap())));
    }

    /// A group whose path cannot be looked at again in the reads
    /// there are for it is not given out: too much behind a bridge,
    /// a bus behind a bridge that configuration space does not
    /// reach, a port that takes the device below it for one of many
    /// functions. The other groups are numbered without it.
    #[test]
    fn a_group_whose_path_cannot_be_read_again_is_not_given_out() {
        let given = |space: &mut Space, lead: u16| {
            let (g, _) = watched(space);
            let m = g.members().iter().find(|m| m.number == lead).copied();
            (m.unwrap().given, g.given, g.withheld)
        };
        let bridge = number(0, 3, 0);
        let mut space = machine_with_paths();
        assert_eq!(given(&mut space, bridge), (Some(2), 5, 0));
        // Five buses behind the bridge: 160 places to look at.
        let mut space = machine_with_paths();
        space.cards.insert(number(0, 3, 0), Card::bridge(3, 7));
        assert_eq!(given(&mut space, bridge), (None, 4, 3));
        assert_eq!(given(&mut space, number(0, 4, 0)).0, Some(2));
        // Four are 124 places, with what is there: within the reads.
        let mut space = machine_with_paths();
        space.cards.remove(&number(3, 1, 0));
        space.cards.insert(number(0, 3, 0), Card::bridge(3, 6));
        let (_, kept) = watched(&mut space);
        assert_eq!(kept[&bridge].len(), 3 + 2 + 31 + 3 * 32);
        assert!(kept[&bridge].len() > usize::from(MOST_WATCHED));
        assert_eq!(given(&mut space, bridge), (None, 4, 2));
        let mut space = machine_with_paths();
        space.cards.remove(&number(3, 1, 0));
        space.cards.insert(number(0, 3, 0), Card::bridge(3, 5));
        let (_, kept) = watched(&mut space);
        assert_eq!(kept[&bridge].len(), 3 + 2 + 31 + 2 * 32);
        assert_eq!(given(&mut space, bridge), (Some(2), 5, 0));
        // One bus behind it that configuration space does not reach.
        let mut space = machine_with_paths();
        space.cards.remove(&number(3, 1, 0));
        space.cards.insert(number(0, 3, 0), Card::bridge(15, 16));
        let (_, kept) = watched(&mut space);
        assert_eq!(kept[&bridge].len(), 3 + 32);
        assert_eq!(given(&mut space, bridge), (None, 5, 1));
        // A port with the bit for many functions set: the port and
        // what is below it.
        let mut space = machine_with_paths();
        space.cards.get_mut(&number(0, 1, 0)).unwrap().bytes[0x68] = 0x20;
        assert_eq!(given(&mut space, number(0, 1, 0)), (None, 3, 2));
        assert_eq!(given(&mut space, number(1, 0, 0)).0, None);
        assert_eq!(given(&mut space, number(0, 4, 0)).0, Some(2));
    }

    /// What a device says of itself is not believed past its bounds:
    /// a list that points in a circle or out of its place ends, a
    /// bridge whose buses cannot be is counted and has nothing behind
    /// it, and with more functions than are kept track of nothing is
    /// apart from anything.
    #[test]
    fn nonsense_from_a_device_ends_and_too_many_functions_are_one_group() {
        let mut space = Space::default();
        let none = iommus_with_unit(0, NOWHERE);
        // A capability list that points at itself, one that points
        // into the header, and an extended list in a circle.
        let mut circle = Card::bridge(1, 1).express(4).control(ALL, ALL);
        circle.bytes[0x40] = 0x01;
        circle.bytes[0x41] = 0x40;
        space.cards.insert(number(0, 1, 0), circle);
        space.cards.insert(number(0, 2, 0), Card::new(0x80, 0));
        // A list that begins inside the header, where bytes that
        // read as a root port's capability lie: not followed, so no
        // port, and its access control is not touched.
        let mut header = Card::bridge(2, 2).express(4).control(ALL, ALL);
        header.bytes[0x34] = 0x10;
        header.bytes[0x10] = 0x10;
        header.bytes[0x12] = 4 << 4;
        space.cards.insert(number(0, 6, 0), header);
        space.cards.insert(number(2, 0, 0), Card::new(0, 0));
        let mut round = Card::new(0, 0).express(0);
        round.bytes[0x100..0x104].copy_from_slice(&0x1001_0001u32.to_le_bytes());
        space.cards.insert(number(0, 2, 1), round);
        space.cards.insert(number(1, 0, 0), Card::new(0, 0));
        // Bridges that lead to their own bus, to none, and backwards.
        space.cards.insert(number(0, 3, 0), Card::bridge(0, 3));
        space.cards.insert(number(0, 4, 0), Card::bridge(0, 0));
        space.cards.insert(number(0, 5, 0), Card::bridge(3, 2));
        space.cards.insert(number(3, 0, 0), Card::new(0, 0));
        let (sets, g) = grouped(&mut space, &none);
        assert_eq!(g.odd, 3);
        assert_eq!(
            sets,
            [
                // No port by what could be read: one with what is
                // behind it.
                std::vec![number(0, 1, 0), number(1, 0, 0)],
                std::vec![number(0, 2, 0), number(0, 2, 1)],
                std::vec![number(0, 3, 0)],
                std::vec![number(0, 4, 0)],
                std::vec![number(0, 5, 0)],
                std::vec![number(0, 6, 0), number(2, 0, 0)],
                std::vec![number(3, 0, 0)],
            ]
        );
        assert!(space.writes.borrow().is_empty());

        // 257 functions, each alone on its own.
        let mut space = Space::default();
        for device in 0..32 {
            for function in 0..8 {
                let more = if function == 0 { 0x80 } else { 0 };
                space.cards.insert(
                    number(0, device, function),
                    Card::new(more, 0).express(0).control(0, 0),
                );
            }
        }
        let (sets, g) = grouped(&mut space, &none);
        assert_eq!((sets.len(), g.beyond), (MOST_FUNCTIONS, 0));
        space.cards.insert(number(1, 0, 0), Card::new(0, 0));
        let (sets, g) = grouped(&mut space, &none);
        assert_eq!((sets.len(), g.beyond), (1, 1));
        assert_eq!(g.members().len(), MOST_FUNCTIONS);
        assert_eq!(g.of(0, number(1, 0, 0)), None);
    }
}
