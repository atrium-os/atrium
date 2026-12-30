//! AMD's IOMMU (AMD-Vi): the values it is given. Which bits a device
//! table entry has, what a command looks like, what goes into the
//! control register. Nothing here touches hardware; the functions
//! make numbers, and the tests say of every number they can make what
//! must hold of it.
//!
//! Layouts: AMD I/O Virtualization Technology specification 48882
//! rev 3.10, §2.2.2 (device table), §2.4 (commands), §3.4 (registers),
//! compared field by field with the register header of FreeBSD's
//! driver (`sys/x86/iommu/amd_reg.h`), which was at hand when the
//! specification was not.
//!
//! Three rules are built into what can be encoded at all (hardware
//! layer design §9):
//!
//! - Every entry is valid and says what happens to DMA: there is no
//!   encoder for an entry the IOMMU passes through.
//! - The entry's bit that lets a device keep translations of its own
//!   (ATS, "I") is never set. No function takes it as a parameter.
//! - No entry lets an interrupt through: interrupt remapping is valid
//!   with an empty table until the kernel has interrupt objects.

/// The registers, as offsets from the base the firmware's table gives.
pub mod register {
    /// Device table base and size.
    pub const DEVICE_TABLE: u64 = 0x0000;
    /// Command buffer base and size.
    pub const COMMAND_BUFFER: u64 = 0x0008;
    /// Event log base and size.
    pub const EVENT_LOG: u64 = 0x0010;
    /// Control.
    pub const CONTROL: u64 = 0x0018;
    /// Exclusion range base. Never programmed: bit 0, its enable, and
    /// bit 1, which lets every device use it whatever its entry
    /// says, are written as zero and read back
    /// ([`super::EXCLUSION_USED`]).
    pub const EXCLUSION_BASE: u64 = 0x0020;
    /// Exclusion range limit. Written as zero with the base.
    pub const EXCLUSION_LIMIT: u64 = 0x0028;
    /// Extended features.
    pub const FEATURES: u64 = 0x0030;
    /// Where the IOMMU reads commands.
    pub const COMMAND_HEAD: u64 = 0x2000;
    /// Where the kernel writes them.
    pub const COMMAND_TAIL: u64 = 0x2008;
    /// Where the unit writes its next event.
    pub const EVENT_TAIL: u64 = 0x2018;
    /// Where the events' reader is.
    pub const EVENT_HEAD: u64 = 0x2010;
    /// Status.
    pub const STATUS: u64 = 0x2020;
}

/// In the exclusion range's base: the range is in use, and every
/// device may use it. With either set, transfers to the range pass
/// the unit untranslated.
pub const EXCLUSION_USED: u64 = 0b11;

/// Status register bits. The positions agree with two independent
/// readings of AMD's specification, read for the fact and nothing
/// taken: Linux's `amd_iommu_types.h` (events 3, page requests 7,
/// guest log 8) and QEMU's `amd_iommu.h` (commands 4, events 3).
pub mod status {
    /// The event log was full and an event was lost. Written as one
    /// to clear it.
    pub const OVERFLOW: u64 = 1 << 0;
    /// An event was written: the unit's own interrupt is sent when
    /// this goes from nought to one, and written as one it is nought
    /// again.
    pub const EVENT_INTERRUPT: u64 = 1 << 1;
    /// The event log is being written.
    pub const EVENTS_RUN: u64 = 1 << 3;
    /// Commands are being read.
    pub const COMMANDS_RUN: u64 = 1 << 4;
    /// The log of page requests is being written.
    pub const REQUESTS_RUN: u64 = 1 << 7;
    /// The log of guests' interrupts is being written.
    pub const GUEST_LOG_RUN: u64 = 1 << 8;
    /// Everything a unit can still be doing after its control
    /// register reads nought.
    pub const RUNS: u64 = EVENTS_RUN | COMMANDS_RUN | REQUESTS_RUN | GUEST_LOG_RUN;
}

/// Control register bits.
pub mod control {
    /// The IOMMU is on.
    pub const ON: u64 = 1 << 0;
    /// Commands are read.
    pub const COMMANDS: u64 = 1 << 12;
    /// The event log is written.
    pub const EVENTS: u64 = 1 << 2;
    /// The unit interrupts when it has written to its event log, as
    /// its own PCI function's message says (kernel spec §7.5).
    pub const EVENT_INTERRUPT: u64 = 1 << 3;
    /// What the kernel writes, and reads back: on, commands read,
    /// the event log written and its interrupt sent, and nothing
    /// else: no guest translation, no page requests.
    pub const VALUE: u64 = ON | COMMANDS | EVENTS | EVENT_INTERRUPT;
}

/// Bytes of one device table entry.
pub const ENTRY_BYTES: u64 = 32;
/// Entries in a full device table: one for each bus, device and
/// function of a segment.
pub const ENTRIES: u64 = 1 << 16;
/// Bytes of a full device table. The kernel never makes a shorter
/// one: a device beyond the table's end is not translated.
pub const TABLE_BYTES: u64 = ENTRIES * ENTRY_BYTES;
/// Bytes of one command.
pub const COMMAND_BYTES: u64 = 16;
/// Entries of the command buffer, as a power of two: one page.
pub const COMMAND_ENTRIES_BITS: u8 = 8;
/// Bytes of the command buffer.
pub const COMMAND_BUFFER_BYTES: u64 = COMMAND_BYTES << COMMAND_ENTRIES_BITS;
/// Bytes of one event.
pub const EVENT_BYTES: u64 = 16;
/// Entries of the event log, as a power of two: one page, the
/// smallest a unit takes.
pub const EVENT_ENTRIES_BITS: u8 = 8;
/// Bytes of the event log.
pub const EVENT_LOG_BYTES: u64 = EVENT_BYTES << EVENT_ENTRIES_BITS;
/// The most levels of table an entry can name. The value 7 in that
/// field means something else and is never written.
pub const MAX_LEVELS: u8 = 6;

const ADDRESS: u64 = 0x000f_ffff_ffff_f000;

/// A device table entry: four words.
pub type Entry = [u64; 4];
/// A command: two words.
pub type Command = [u64; 2];

mod entry {
    pub const VALID: u64 = 1 << 0;
    pub const TRANSLATION_VALID: u64 = 1 << 1;
    pub const LEVELS_SHIFT: u32 = 9;
    pub const READ: u64 = 1 << 61;
    pub const WRITE: u64 = 1 << 62;
    /// In the second word (the entry's bit 98): nothing the unit
    /// refuses the device is written to the log.
    pub const QUIET: u64 = 1 << 34;
    /// In the third word: the interrupt table is valid.
    pub const INTERRUPTS_VALID: u64 = 1 << 0;
    /// In the third word: how many entries the interrupt table has,
    /// as a power of two.
    pub const INTERRUPT_LENGTH_SHIFT: u32 = 1;
    /// In the third word: where the interrupt table is, a multiple
    /// of 64.
    pub const INTERRUPT_TABLE: u64 = 0x000f_ffff_ffff_ffc0;
    /// In the third word: what becomes of an interrupt the device
    /// sends. Nothing set is "refused"; this is "looked up in the
    /// table"; the value between them, "passed on as sent", is
    /// never written.
    pub const INTERRUPTS_LOOKED_UP: u64 = 2 << 60;
}

/// An entry of an interrupt table as a unit reads it that was not
/// told of the wide form: four bytes.
pub const INTERRUPT_ENTRY_BYTES: u64 = 4;
/// How many entries a group's interrupt table has, as a power of
/// two: what a device's message may name is below this.
pub const INTERRUPT_ENTRIES_BITS: u8 = 6;
/// The bytes of one group's interrupt table.
pub const INTERRUPT_TABLE_BYTES: u64 = INTERRUPT_ENTRY_BYTES << INTERRUPT_ENTRIES_BITS;
/// An entry of an interrupt table that refuses what names it.
pub const INTERRUPT_REFUSED: u32 = 0;

mod interrupt {
    /// The entry is looked at; without it the interrupt is refused.
    pub const ON: u32 = 1 << 0;
    pub const DESTINATION_SHIFT: u32 = 8;
    pub const VECTOR_SHIFT: u32 = 16;
}

/// The third word of the entry of a device whose interrupts are
/// looked up in the table at `table`, which has
/// [`INTERRUPT_TABLE_BYTES`] bytes: an interrupt that names an entry
/// beyond it, or one that refuses, is refused, and nothing of what a
/// device can send besides (INIT, NMI, the pins' kinds) is passed
/// on. `None` if `table` is no multiple of 64 or beyond what the
/// word holds.
#[must_use]
pub fn looked_up(table: u64) -> Option<u64> {
    if table & !entry::INTERRUPT_TABLE != 0 {
        return None;
    }
    let length = u64::from(INTERRUPT_ENTRIES_BITS).checked_shl(entry::INTERRUPT_LENGTH_SHIFT)?;
    Some(entry::INTERRUPTS_VALID | length | table | entry::INTERRUPTS_LOOKED_UP)
}

/// The entry of an interrupt table that sends what names it to the
/// processor with this number at its interrupt controller, at this
/// vector: one processor, by its number, as a plain interrupt.
/// `None` for a number the narrow entry cannot hold, 255 and above
/// (255 would be every processor).
#[must_use]
pub fn interrupt_entry(processor: u32, vector: u8) -> Option<u32> {
    let processor = u8::try_from(processor).ok().filter(|p| *p != u8::MAX)?;
    let to = u32::from(processor).checked_shl(interrupt::DESTINATION_SHIFT)?;
    let vector = u32::from(vector).checked_shl(interrupt::VECTOR_SHIFT)?;
    Some(interrupt::ON | to | vector)
}

/// The entry of a device that may do nothing: every read and write
/// is refused, and every interrupt, and the unit's log says nothing
/// of it ([`second`]).
#[must_use]
pub const fn blocked() -> Entry {
    [
        entry::VALID | entry::TRANSLATION_VALID,
        entry::QUIET,
        entry::INTERRUPTS_VALID,
        0,
    ]
}

/// The entry of a device whose reads and writes go through the tables
/// at `root` (the address of a page), `levels` deep, as domain
/// `domain`. Interrupts are refused as in [`blocked`]. `None` if
/// `root` is not the address of a page or `levels` is not 1 to
/// [`MAX_LEVELS`].
#[must_use]
pub fn translating(root: u64, levels: u8, domain: u16) -> Option<Entry> {
    if root & !ADDRESS != 0 || levels == 0 || levels > MAX_LEVELS {
        return None;
    }
    let levels = u64::from(levels).checked_shl(entry::LEVELS_SHIFT)?;
    let [word, quiet, interrupts, _] = blocked();
    Some([
        word | levels | root | entry::READ | entry::WRITE,
        u64::from(domain) | quiet,
        interrupts,
        0,
    ])
}

/// The second word of an entry, with the log told what the unit
/// refuses the device, or not (kernel spec §7.5).
#[must_use]
pub const fn second(word: u64, told: bool) -> u64 {
    match told {
        true => word & !entry::QUIET,
        false => word | entry::QUIET,
    }
}

/// Where the interrupt table is that the third word of a device's
/// entry names; nought for an entry that names none.
#[must_use]
pub const fn table_named(third: u64) -> u64 {
    third & entry::INTERRUPT_TABLE
}

/// What goes into the device table register for a full table at
/// `base`. `None` if `base` is not the address of a page.
#[must_use]
pub fn device_table(base: u64) -> Option<u64> {
    // The size field is the number of pages less one.
    let pages = TABLE_BYTES.checked_shr(12)?.checked_sub(1)?;
    (base & !ADDRESS == 0).then_some(base | pages)
}

/// What goes into the command buffer register for the buffer at
/// `base`. `None` if `base` is not the address of a page.
#[must_use]
pub fn command_buffer(base: u64) -> Option<u64> {
    let size = u64::from(COMMAND_ENTRIES_BITS).checked_shl(56)?;
    (base & !ADDRESS == 0).then_some(base | size)
}

/// What goes into the event log register for the log at `base`.
/// `None` if `base` is not the address of a page.
#[must_use]
pub fn event_log(base: u64) -> Option<u64> {
    let size = u64::from(EVENT_ENTRIES_BITS).checked_shl(56)?;
    (base & !ADDRESS == 0).then_some(base | size)
}

/// Where the event after the one at `head` is: both are byte offsets
/// into the log.
#[must_use]
pub fn next_event(head: u64) -> u64 {
    head.wrapping_add(EVENT_BYTES) & EVENT_LOG_BYTES.wrapping_sub(1) & !0xf
}

/// Whose doing an event is. Nothing else of an event is acted on:
/// the rest of it is said or counted, never followed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// A device's access was refused: it read or wrote where its
    /// entry and its domain's tables do not let it (code 2).
    Refused,
    /// A device asked for something no device may here (codes 8 and
    /// 9: a request that is not valid, a page request).
    Device,
    /// The unit's own: an entry or a command it could not take as
    /// written, a fault of the hardware while it read a table or a
    /// command, a device that did not answer an invalidation (codes
    /// 1, 3, 4, 5, 6, 7). The kernel wrote what it read, or the
    /// machine is faulty; either way nothing it holds back can be
    /// relied on.
    ///
    /// Nothing a device can cause may be of this kind. Code 7 is
    /// here only while no device is given a translation cache of
    /// its own: none is ever asked to forget, so none can fail to
    /// answer. With such devices it becomes a device's doing.
    Unit,
    /// A code this code does not know.
    Unknown,
}

/// One event of a unit's log, as far as it is read: the code picks
/// the kind, and the device number and the address are for saying.
/// The positions (code in the top four bits of the first word, the
/// device's number in its lowest sixteen, an address in the second
/// word) agree with two independent readings of AMD's specification,
/// read for the fact and nothing taken: Linux's `amd_iommu_types.h`
/// and QEMU's `amd_iommu.c`. So do the two flags (bits 51 and 53),
/// with the first of them and with Vaahana's unit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Event {
    /// Whose doing.
    pub kind: Kind,
    /// The unit's code for it.
    pub code: u8,
    /// The number the unit knows the device by; for some of the
    /// unit's own events, nothing.
    pub device: u16,
    /// The address the event is about: the one a device asked for,
    /// or where the unit read what it could not take.
    pub address: u64,
    /// For a refused access: it was a write.
    pub write: bool,
    /// For a refused access: it was an interrupt's, or fell in the
    /// addresses that are interrupts'.
    pub interrupt: bool,
}

/// What two words of the log say.
#[must_use]
pub fn event(words: [u64; 2]) -> Event {
    let [first, address] = words;
    let code = u8::try_from(first >> 60 & 0xf).unwrap_or(0);
    let kind = match code {
        2 => Kind::Refused,
        8 | 9 => Kind::Device,
        1 | 3..=7 => Kind::Unit,
        _ => Kind::Unknown,
    };
    Event {
        kind,
        code,
        device: u16::try_from(first & 0xffff).unwrap_or(0),
        address,
        write: first >> 53 & 1 == 1,
        interrupt: first >> 51 & 1 == 1,
    }
}

const fn op(code: u64) -> u64 {
    code << 60
}

/// "Store `serial` at `store` when every command before this one is
/// done": how the kernel learns that an invalidation has been
/// answered. `None` if `store` is not the address of a word.
#[must_use]
pub fn completion_wait(store: u64, serial: u64) -> Option<Command> {
    const STORE: u64 = 1 << 0;
    (store & !(ADDRESS | 0xff8) == 0).then_some([op(1) | store | STORE, serial])
}

/// "Read this device's table entry again."
#[must_use]
pub fn invalidate_entry(device: u16) -> Command {
    [op(2) | u64::from(device), 0]
}

const SIZED: u64 = 1 << 0;
/// Forget cached pointers to tables too, not only translations: a
/// table may have been taken out (review finding C19-1).
const TABLES_TOO: u64 = 1 << 1;

/// "Forget what you hold of domain `domain` for the `2^bits` bytes at
/// `address`", tables included. `None` if `bits` is not 12 to 51 or
/// `address` is not a multiple of the size.
#[must_use]
pub fn invalidate_pages(domain: u16, address: u64, bits: u8) -> Option<Command> {
    if !(12..=51).contains(&bits) {
        return None;
    }
    let size = 1u64.checked_shl(u32::from(bits))?;
    if address & !ADDRESS != 0 || address & size.wrapping_sub(1) != 0 {
        return None;
    }
    let first = op(3) | u64::from(domain).checked_shl(32)?;
    if bits == 12 {
        return Some([first, address | TABLES_TOO]);
    }
    // A larger size is said by ones in the address below its highest
    // bit, down to bit 12.
    let ones = size.checked_shr(1)?.wrapping_sub(1) & ADDRESS;
    Some([first, address | ones | SIZED | TABLES_TOO])
}

/// "Forget everything you hold of domain `domain`."
#[must_use]
pub fn invalidate_domain(domain: u16) -> Command {
    [
        op(3) | (u64::from(domain) << 32),
        0x7fff_ffff_ffff_f000 | SIZED | TABLES_TOO,
    ]
}

/// "Read this device's interrupt table again."
#[must_use]
pub fn invalidate_interrupts(device: u16) -> Command {
    [op(5) | u64::from(device), 0]
}

/// "Forget everything you hold: every device's entry, every
/// interrupt table, every translation." Only for a unit that says
/// it has the command ([`HAS_FORGET_ALL`]).
#[must_use]
pub const fn invalidate_all() -> Command {
    [op(8), 0]
}

/// In the extended features: the unit takes [`invalidate_all`].
pub const HAS_FORGET_ALL: u64 = 1 << 6;

/// Where the command after the one at `tail` goes: both are byte
/// offsets into the buffer.
#[must_use]
pub fn next(tail: u64) -> u64 {
    tail.wrapping_add(COMMAND_BYTES) & COMMAND_BUFFER_BYTES.wrapping_sub(1) & !0xf
}

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::panic
)]
mod tests {
    use super::*;

    /// The fields of an entry, read back with shifts written out here
    /// a second time from the specification's table.
    struct Seen {
        valid: bool,
        translation_valid: bool,
        levels: u64,
        root: u64,
        read: bool,
        write: bool,
        domain: u64,
        keeps_translations: bool,
        exclusion: bool,
        /// What becomes of a device's port I/O messages and of its
        /// system management messages (the bus's own ranges, below
        /// 1 TiB): 0 is refused.
        port_io: u64,
        system_management: u64,
        interrupts_valid: bool,
        interrupt_control: u64,
        passes: u64,
        rest: [u64; 4],
    }

    fn seen(e: Entry) -> Seen {
        let bit = |w: usize, b: u32| e[w] >> b & 1 == 1;
        Seen {
            valid: bit(0, 0),
            translation_valid: bit(0, 1),
            levels: e[0] >> 9 & 7,
            root: e[0] & 0x000f_ffff_ffff_f000,
            read: bit(0, 61),
            write: bit(0, 62),
            domain: e[1] & 0xffff,
            keeps_translations: bit(1, 32),
            exclusion: bit(1, 39),
            port_io: e[1] >> 35 & 3,
            system_management: e[1] >> 40 & 3,
            interrupts_valid: bit(2, 0),
            interrupt_control: e[2] >> 60 & 3,
            // INIT, ExtInt, NMI, LINT0, LINT1.
            passes: e[2] >> 56 & 0b1100_0111,
            rest: [
                e[0] & !(3 | 7 << 9 | 0x000f_ffff_ffff_f000 | 3 << 61),
                e[1] & !(0xffff | 1 << 34),
                e[2] & !(1 | 0xf << 1 | 0x000f_ffff_ffff_ffc0 | 3 << 60),
                e[3],
            ],
        }
    }

    /// What holds of every entry there is a way to make.
    fn lawful(e: Entry) {
        let s = seen(e);
        assert!(
            s.valid && s.translation_valid,
            "the IOMMU would pass DMA through"
        );
        assert!(!s.keeps_translations, "the device may keep translations");
        assert!(!s.exclusion);
        assert!(
            s.port_io == 0 && s.system_management == 0,
            "a message of the bus's own would be passed on"
        );
        assert!(s.interrupts_valid && s.passes == 0);
        // Refused, or looked up in a table of 64 entries at a
        // multiple of 64; never passed on as sent.
        let table = e[2] & 0x000f_ffff_ffff_ffc0;
        let length = e[2] >> 1 & 0xf;
        match s.interrupt_control {
            0 => assert_eq!((table, length), (0, 0)),
            2 => assert_eq!(length, 6),
            other => panic!("interrupt control {other}"),
        }
        assert_eq!(e[2] >> 5 & 1, 0, "unmapped interrupts would be ignored");
        assert_ne!(s.levels, 7);
        assert_eq!(s.rest, [0; 4], "a bit nobody decided");
        // Without tables, no access.
        assert!(s.levels != 0 || (!s.read && !s.write && s.root == 0));
    }

    /// The third word of a device whose interrupts are looked up,
    /// and an entry of the table, by the bit positions of the
    /// specification's tables written out here a second time: valid
    /// (bit 0), length as a power of two (1 to 4), the table (6 to
    /// 51), the control (60 and 61); in an entry, on (0), the kind (2
    /// to 4, zero is plain), the destination mode (6, zero is by
    /// number), the destination (8 to 15), the vector (16 to 23).
    #[test]
    fn a_looked_up_interrupt_names_its_table_and_an_entry_one_processor() {
        assert_eq!(looked_up(0x1234_5040), Some(0x2000_0000_1234_504d));
        lawful([3, 0, looked_up(0x1234_5040).unwrap(), 0]);
        for bad in [1, 0x20, 0x3f, 1 << 52, u64::MAX] {
            assert_eq!(looked_up(0x1000 | bad), None, "{bad:#x}");
        }
        assert_eq!(INTERRUPT_TABLE_BYTES, 256);
        assert_eq!(interrupt_entry(3, 0x41), Some(0x0041_0301));
        assert_eq!(interrupt_entry(0, 0x30), Some(0x0030_0001));
        assert_eq!(interrupt_entry(254, 0xaf), Some(0x00af_fe01));
        for wide in [255, 256, u32::MAX] {
            assert_eq!(interrupt_entry(wide, 0x41), None);
        }
        for processor in 0..255 {
            for vector in [0x30, 0x7f, 0xaf, 0xff] {
                let e = interrupt_entry(processor, vector).unwrap();
                assert_eq!(e & 1, 1);
                // Faults are logged; a plain interrupt; no answer is
                // asked for; by number; not a guest's.
                assert_eq!(e >> 1 & 0x7f, 0);
                assert_eq!((e >> 8 & 0xff, e >> 16 & 0xff), (processor, vector.into()));
                assert_eq!(e >> 24, 0);
            }
        }
        assert_eq!(INTERRUPT_REFUSED & 1, 0);
    }

    #[test]
    fn a_blocked_entry_is_valid_and_allows_nothing() {
        assert_eq!(blocked(), [3, 1 << 34, 1, 0]);
        lawful(blocked());
        let s = seen(blocked());
        assert!(!s.read && !s.write && s.levels == 0 && s.domain == 0);
    }

    #[test]
    fn every_entry_that_can_be_made_is_lawful_and_says_what_was_asked() {
        assert_eq!(
            translating(0x1234_5000, 4, 7),
            Some([0x6000_0000_1234_5803, 7 | 1 << 34, 1, 0])
        );
        let mut made = 0;
        for levels in 0..=255u8 {
            for shift in 0..64 {
                for low in [0u64, 1, 0x800, 0xfff] {
                    for domain in [0u16, 1, 0x8000, u16::MAX] {
                        let root = (1u64 << shift) | low;
                        let fine =
                            root & 0xfff == 0 && root >> 52 == 0 && (1..=6).contains(&levels);
                        let e = translating(root, levels, domain);
                        assert_eq!(e.is_some(), fine, "{root:#x} {levels}");
                        if let Some(e) = e {
                            made += 1;
                            lawful(e);
                            let s = seen(e);
                            assert_eq!(
                                (s.root, s.levels, s.domain),
                                (root, levels.into(), domain.into())
                            );
                            assert!(s.read && s.write);
                        }
                    }
                }
            }
        }
        assert_eq!(made, 6 * 40 * 4);
    }

    #[test]
    fn the_registers_get_a_full_table_and_a_page_of_commands() {
        assert_eq!(TABLE_BYTES, 2 << 20);
        assert_eq!(COMMAND_BUFFER_BYTES, 4096);
        assert_eq!(device_table(0x4000_0000), Some(0x4000_01ff));
        assert_eq!(command_buffer(0x7000), Some(0x0800_0000_0000_7000));
        for bad in [1, 0x800, 1 << 52, u64::MAX] {
            assert_eq!(device_table(bad), None);
            assert_eq!(command_buffer(bad), None);
        }
        assert_eq!(event_log(0x9000), Some(0x0800_0000_0000_9000));
        assert_eq!(event_log(0x9800), None);
        // On, commands read, the event log written and its interrupt
        // sent, and no bit the kernel has not decided: above all not
        // guest translation.
        assert_eq!(control::VALUE, 0x100d);
        // The exclusion range's enable is bit 0 of its base register,
        // which is written as zero.
        assert_eq!(register::EXCLUSION_BASE, 0x20);
    }

    #[test]
    fn commands_are_what_the_specification_draws() {
        assert_eq!(
            completion_wait(0x10_0008, 0xdead),
            Some([0x1000_0000_0010_0009, 0xdead])
        );
        // Not an interrupt (bit 1), not a word that is not one.
        for store in (0..64).map(|s| 1u64 << s) {
            let c = completion_wait(store, u64::MAX);
            assert_eq!(c.is_some(), (3..52).contains(&store.trailing_zeros()));
            if let Some([first, serial]) = c {
                assert_eq!(first, 1 << 60 | store | 1);
                assert_eq!(serial, u64::MAX);
            }
        }
        assert_eq!(invalidate_entry(0xbeef), [0x2000_0000_0000_beef, 0]);
        assert_eq!(invalidate_interrupts(0x0102), [0x5000_0000_0000_0102, 0]);
        assert_eq!(
            invalidate_domain(0xffff),
            [0x3000_ffff_0000_0000, 0x7fff_ffff_ffff_f003]
        );
        // One page: no size bit. Tables always too.
        assert_eq!(
            invalidate_pages(7, 0x20_0000, 12),
            Some([0x3000_0007_0000_0000, 0x20_0002])
        );
        assert_eq!(
            invalidate_pages(7, 0x20_0000, 13),
            Some([0x3000_0007_0000_0000, 0x20_0003])
        );
        assert_eq!(
            invalidate_pages(7, 0x20_0000, 21),
            Some([0x3000_0007_0000_0000, 0x2f_f003])
        );
    }

    #[test]
    fn an_invalidation_covers_what_was_asked_and_no_less() {
        // The range a command names, worked out the way the
        // specification describes it: the lowest zero bit from bit 12
        // upwards gives the size.
        fn range(c: Command) -> (u64, u64) {
            let word = c[1];
            assert_eq!(word & 2, 2, "tables not forgotten");
            if word & 1 == 0 {
                return (word & ADDRESS, 4096);
            }
            let zero = (12..64).find(|b| word >> b & 1 == 0).unwrap();
            let size = 1u64 << (zero + 1);
            (word & ADDRESS & !(size - 1), size)
        }
        let mut made = 0;
        for bits in 0..=64u8 {
            for at in [0u64, 1, 3, 0x7f, 0x1_0001] {
                for nudge in [0u64, 8, 0x1000] {
                    let address = at.checked_shl(bits.into()).unwrap_or(0) | nudge;
                    let size = 1u128 << bits;
                    let fine = (12..=51).contains(&bits)
                        && address >> 52 == 0
                        && u128::from(address) % size == 0;
                    let c = invalidate_pages(9, address, bits);
                    assert_eq!(c.is_some(), fine, "{address:#x} {bits}");
                    if let Some(c) = c {
                        made += 1;
                        assert_eq!(c[0], 3 << 60 | 9 << 32);
                        assert_eq!(range(c), (address, 1 << bits));
                    }
                }
            }
        }
        assert!(made > 150, "{made}");
    }

    #[test]
    fn the_command_buffer_is_a_ring_of_whole_commands() {
        let mut at = 0;
        for n in 1..=3 * 256u64 {
            at = next(at);
            assert_eq!(at, n * 16 % 4096);
        }
        // Whatever the register says, the next place is in the buffer
        // and is a command's.
        for junk in [u64::MAX, 4095, 4096, 7, 0xffff_fff0] {
            assert!(next(junk) < COMMAND_BUFFER_BYTES && next(junk).is_multiple_of(16));
        }
    }
}
