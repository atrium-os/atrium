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
fn capability<C: Config>(config: &C, at: u64, id: u16) -> Option<u64> {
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
/// back; a function that does not take it is as one without.
fn stands<C: Config>(config: &mut C, f: &Function) -> (Stands, bool) {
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
        let (stands, odd) = stands(c, &f);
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
