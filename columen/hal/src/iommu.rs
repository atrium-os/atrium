//! Driving one AMD IOMMU: which register is written when (hardware
//! layer design §5e, H5-1). The values are `amdvi`'s; here is their
//! order, over a trait, so that the order runs under test on a host
//! and is the same at boot and afterwards.

use crate::amdvi;

/// The memory and the registers an IOMMU is driven through.
pub trait Io {
    /// Read a word of the hardware layer's own memory.
    fn load(&self, at: u64) -> u64;
    /// Write one.
    fn store(&mut self, at: u64, word: u64);
    /// Read the register at `offset` of the unit whose registers
    /// begin at `unit`. `None` if there is no way to it.
    fn register(&self, unit: u64, offset: u64) -> Option<u64>;
    /// Write one. `false`, and nothing written, if there is no way
    /// to it.
    fn set_register(&mut self, unit: u64, offset: u64, word: u64) -> bool;
}

/// One IOMMU, as it is driven.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Unit {
    /// Its registers.
    pub registers: u64,
    /// Its device table: [`amdvi::TABLE_BYTES`] of the hardware
    /// layer's own memory.
    pub table: u64,
    /// Its command buffer: [`amdvi::COMMAND_BUFFER_BYTES`] likewise.
    pub commands: u64,
    /// The word it writes a record's number to when it has done what
    /// was asked before.
    pub answer: u64,
}

/// Why a unit cannot be used. Each stops the machine: with a unit
/// that is not as set, some device writes where it likes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refused {
    /// There is no way to one of its registers.
    Register(u64),
    /// It stayed on when it was switched off: what its control
    /// register read then.
    StaysOn(u64),
    /// It went on reading commands or writing a log after it was
    /// switched off, for all the looks it has: what its status
    /// register read last.
    StillRuns(u64),
    /// Its table or its command buffer is not whole pages of memory
    /// it can name.
    Memory,
    /// Its control register does not read as written: what it read.
    Control(u64),
    /// Its exclusion range stays in use when it is switched off:
    /// what the range's base read.
    Exclusion(u64),
    /// It did not take commands in the time it has.
    CommandsFull,
    /// It did not answer a wait in the time it has.
    NoAnswer,
}

/// How often the IOMMU's read pointer is looked at before a full
/// command buffer is given up as stuck.
pub const COMMAND_SPINS: u32 = 1 << 20;

/// How often a unit's status is looked at for it to have stopped
/// what the firmware had it doing.
pub const OFF_LOOKS: u32 = 1 << 20;

fn read(io: &impl Io, unit: u64, offset: u64) -> Result<u64, Refused> {
    io.register(unit, offset).ok_or(Refused::Register(offset))
}

fn write(io: &mut impl Io, unit: u64, offset: u64, word: u64) -> Result<(), Refused> {
    io.set_register(unit, offset, word)
        .then_some(())
        .ok_or(Refused::Register(offset))
}

/// What the firmware left unread in a unit's event log: where the
/// reader is and where the unit writes next, if the unit was doing
/// anything and the two differ. Read before [`off`], which throws
/// the log away; nothing of the log itself is read, it is in memory
/// that was the firmware's.
///
/// # Errors
/// [`Refused::Register`].
pub fn left_unread(io: &impl Io, registers: u64) -> Result<Option<(u64, u64)>, Refused> {
    if read(io, registers, amdvi::register::CONTROL)? == 0 {
        return Ok(None);
    }
    let head = read(io, registers, amdvi::register::EVENT_HEAD)?;
    let tail = read(io, registers, amdvi::register::EVENT_TAIL)?;
    Ok((head != tail).then_some((head, tail)))
}

/// Switch off a unit the firmware left on, before anything of it is
/// changed: its table's address must not change under it while it
/// translates, nor its command buffer's while it reads a command.
/// Whether it was on. It has stopped when its control register reads
/// nought and its status says that no command is read and no log
/// written; only then is any other register of it written.
///
/// From here until [`start`] the unit holds no device back. What
/// holds them is that none may start a transfer: the caller has
/// looked at every function first.
///
/// # Errors
/// [`Refused::Register`]; [`Refused::StaysOn`]; [`Refused::StillRuns`].
pub fn off(io: &mut impl Io, registers: u64) -> Result<bool, Refused> {
    let control = read(io, registers, amdvi::register::CONTROL)?;
    if control != 0 {
        // Everything it does goes off with it: its logs and
        // interrupts were the firmware's and point into memory that
        // is no longer the firmware's.
        write(io, registers, amdvi::register::CONTROL, 0)?;
        match read(io, registers, amdvi::register::CONTROL)? {
            0 => {}
            still => return Err(Refused::StaysOn(still)),
        }
    }
    let mut looks = 0u32;
    loop {
        let status = read(io, registers, amdvi::register::STATUS)?;
        if status & amdvi::status::RUNS == 0 {
            return Ok(control & amdvi::control::ON != 0);
        }
        looks = looks.saturating_add(1);
        if looks >= OFF_LOOKS {
            return Err(Refused::StillRuns(status));
        }
    }
}

/// Bring one IOMMU up: every device blocked, then the IOMMU on, and
/// its control register read back.
///
/// # Errors
/// [`Refused::Memory`] before anything is written to a register;
/// [`Refused::Register`]; [`Refused::Exclusion`]; [`Refused::Control`].
pub fn start(io: &mut impl Io, unit: &Unit) -> Result<(), Refused> {
    let (Some(table), Some(commands)) = (
        amdvi::device_table(unit.table),
        amdvi::command_buffer(unit.commands),
    ) else {
        return Err(Refused::Memory);
    };
    let blocked = amdvi::blocked();
    let mut at = unit.table;
    for _ in 0..amdvi::ENTRIES {
        for word in blocked {
            io.store(at, word);
            at = at.wrapping_add(8);
        }
    }
    io.store(unit.answer, 0);
    let registers = unit.registers;
    write(io, registers, amdvi::register::DEVICE_TABLE, table)?;
    write(io, registers, amdvi::register::COMMAND_BUFFER, commands)?;
    write(io, registers, amdvi::register::COMMAND_HEAD, 0)?;
    write(io, registers, amdvi::register::COMMAND_TAIL, 0)?;
    // The exclusion range is never used, whatever the firmware had
    // there: a transfer to it would pass the unit as it is (review
    // finding C-H5-23). Off, and read to be off, before the unit is
    // on.
    write(io, registers, amdvi::register::EXCLUSION_BASE, 0)?;
    write(io, registers, amdvi::register::EXCLUSION_LIMIT, 0)?;
    let exclusion = read(io, registers, amdvi::register::EXCLUSION_BASE)?;
    if exclusion & amdvi::EXCLUSION_USED != 0 {
        return Err(Refused::Exclusion(exclusion));
    }
    write(
        io,
        registers,
        amdvi::register::CONTROL,
        amdvi::control::VALUE,
    )?;
    match read(io, registers, amdvi::register::CONTROL)? {
        amdvi::control::VALUE => Ok(()),
        other => Err(Refused::Control(other)),
    }
}

/// Have a unit that was just switched on forget everything it may
/// hold from before: entries of the device table, interrupt tables
/// and translations it read while the firmware had it on, under any
/// device's number and any domain's. A unit is told of each change
/// to its tables, and this is the change from the firmware's tables
/// to the kernel's. With one command where the unit has it, else
/// number by number. The caller waits for the answer.
///
/// (Seen under KVM, 2026-12-23: an interrupt route made while the
/// emulated unit was off stayed in use after it was switched on with
/// every entry blocked, until the unit was told.)
///
/// # Errors
/// As [`command`].
pub fn forget_all(io: &mut impl Io, unit: &Unit) -> Result<(), Refused> {
    let features = read(io, unit.registers, amdvi::register::FEATURES)?;
    if features & amdvi::HAS_FORGET_ALL != 0 {
        return command(io, unit, amdvi::invalidate_all());
    }
    for number in 0..=u16::MAX {
        command(io, unit, amdvi::invalidate_entry(number))?;
        command(io, unit, amdvi::invalidate_interrupts(number))?;
    }
    for number in 0..=u16::MAX {
        command(io, unit, amdvi::invalidate_domain(number))?;
    }
    Ok(())
}

/// What is kept of one device function, or of one number a function
/// is also known by, for the machine that runs: which unit it is
/// behind, the number the unit knows it by, and its group. One word
/// each, in memory the boot leaves for them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Function {
    /// Which of the machine's units.
    pub unit: u8,
    /// The number the unit knows it by.
    pub id: u16,
    /// Its group.
    pub group: u16,
}

impl Function {
    const PRESENT: u64 = 1 << 63;

    /// The word that is kept.
    #[must_use]
    pub fn word(self) -> u64 {
        Self::PRESENT
            | u64::from(self.id)
            | u64::from(self.group) << 16
            | u64::from(self.unit) << 32
    }

    /// What a kept word says. `None` for a word that is no
    /// function's: zero, or with anything set that [`Function::word`]
    /// does not set.
    #[must_use]
    pub fn read(word: u64) -> Option<Function> {
        let function = Function {
            unit: u8::try_from(word >> 32 & 0xff).ok()?,
            id: u16::try_from(word & 0xffff).ok()?,
            group: u16::try_from(word >> 16 & 0xffff).ok()?,
        };
        (function.word() == word).then_some(function)
    }
}

/// The number a unit knows the domain of a group by: the group's own,
/// and never zero, which is what a blocked entry says. A domain with
/// several groups attached is several domains to a unit, which costs
/// a command for each when something is forgotten and needs no
/// numbers handed out or taken back.
#[must_use]
pub fn domain_number(group: u16) -> Option<u16> {
    group.checked_add(1)
}

/// Write the entry of the device a unit knows as `id`, and tell the
/// unit to read it again. The entry never reads as anything but the
/// old one, a blocked one, or the new one: the first word, which
/// says whether and from where the device's addresses are
/// translated, is written as a blocked one first and as the new one
/// last, with the domain's number between. The words about
/// interrupts stay as [`start`] wrote them.
///
/// # Errors
/// As [`command`].
pub fn set_entry(
    io: &mut impl Io,
    unit: &Unit,
    id: u16,
    entry: amdvi::Entry,
) -> Result<(), Refused> {
    let at = u64::from(id)
        .checked_mul(amdvi::ENTRY_BYTES)
        .and_then(|offset| unit.table.checked_add(offset))
        .ok_or(Refused::Memory)?;
    let second = at.checked_add(8).ok_or(Refused::Memory)?;
    let [blocked, ..] = amdvi::blocked();
    let [first, number, ..] = entry;
    io.store(at, blocked);
    io.store(second, number);
    io.store(at, first);
    command(io, unit, amdvi::invalidate_entry(id))
}

/// Put one command at the tail of a unit's buffer and tell the unit.
///
/// # Errors
/// [`Refused::CommandsFull`] if the unit has not read on after
/// [`COMMAND_SPINS`] looks: nothing is written over a command it has
/// not read. [`Refused::Register`].
pub fn command(io: &mut impl Io, unit: &Unit, command: amdvi::Command) -> Result<(), Refused> {
    let inside = amdvi::COMMAND_BUFFER_BYTES.wrapping_sub(amdvi::COMMAND_BYTES);
    let tail = read(io, unit.registers, amdvi::register::COMMAND_TAIL)? & inside;
    let next = amdvi::next(tail);
    let mut spins = 0u32;
    while read(io, unit.registers, amdvi::register::COMMAND_HEAD)? & inside == next {
        spins = spins.saturating_add(1);
        if spins >= COMMAND_SPINS {
            return Err(Refused::CommandsFull);
        }
    }
    let at = unit.commands.wrapping_add(tail);
    let [first, second] = command;
    io.store(at, first);
    io.store(at.wrapping_add(8), second);
    write(io, unit.registers, amdvi::register::COMMAND_TAIL, next)
}

/// Ask a unit to write `serial` to its answer word once it has done
/// everything asked before, and look at the word up to `looks` times
/// until it has. How many looks it took.
///
/// At boot, as the first command of all: a unit that does not answer
/// this one would hang every later wait.
///
/// # Errors
/// [`Refused::NoAnswer`]; what [`command`] refuses;
/// [`Refused::Memory`] for an answer word the unit cannot be told of.
pub fn wait(io: &mut impl Io, unit: &Unit, serial: u64, looks: u32) -> Result<u32, Refused> {
    let asked = amdvi::completion_wait(unit.answer, serial).ok_or(Refused::Memory)?;
    command(io, unit, asked)?;
    for look in 1..=looks {
        if io.load(unit.answer) == serial {
            return Ok(look);
        }
        core::hint::spin_loop();
    }
    Err(Refused::NoAnswer)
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
    extern crate std;
    use super::*;
    use std::collections::BTreeMap;
    use std::vec::Vec;

    const UNIT: Unit = Unit {
        registers: 0xfeb8_0000,
        table: 0x7000_0000,
        commands: 0x7020_0000,
        answer: 0x7020_1000,
    };

    /// A unit that does what its registers are told, as far as these
    /// tests ask: it takes commands when it is on and its buffer is
    /// enabled, and answers a wait.
    #[derive(Default)]
    struct Fake {
        memory: BTreeMap<u64, u64>,
        registers: BTreeMap<u64, u64>,
        /// `('m' | 'r', address or offset, word)` of every write.
        wrote: Vec<(char, u64, u64)>,
        /// Bits of the control register that read as set whatever
        /// is written.
        sticky: u64,
        /// The same of the exclusion range's base.
        excludes: u64,
        /// The unit reads no commands.
        deaf: bool,
        /// It reads them and answers nothing.
        mute: bool,
        /// How many looks at the answer word pass before it is
        /// written.
        slow: std::cell::Cell<u32>,
        pending: std::cell::Cell<Option<(u64, u64)>>,
        /// How often a register was read.
        reads: std::cell::Cell<u32>,
        /// How many looks at the status pass before the unit has
        /// stopped what it was doing when it was switched off.
        winds_down: std::cell::Cell<u32>,
    }

    impl Io for Fake {
        fn load(&self, at: u64) -> u64 {
            if let Some((place, word)) = self.pending.get() {
                if place == at {
                    if self.slow.get() == 0 {
                        return word;
                    }
                    self.slow.set(self.slow.get() - 1);
                }
            }
            *self.memory.get(&at).unwrap_or(&0)
        }
        fn store(&mut self, at: u64, word: u64) {
            self.wrote.push(('m', at, word));
            self.memory.insert(at, word);
        }
        fn register(&self, unit: u64, offset: u64) -> Option<u64> {
            self.reads.set(self.reads.get() + 1);
            (unit == UNIT.registers).then(|| {
                let word = *self.registers.get(&offset).unwrap_or(&0);
                if offset == amdvi::register::CONTROL {
                    word | self.sticky
                } else if offset == amdvi::register::EXCLUSION_BASE {
                    word | self.excludes
                } else if offset == amdvi::register::STATUS && self.winds_down.get() > 0 {
                    self.winds_down.set(self.winds_down.get() - 1);
                    word | amdvi::status::COMMANDS_RUN | amdvi::status::EVENTS_RUN
                } else {
                    word
                }
            })
        }
        fn set_register(&mut self, unit: u64, offset: u64, word: u64) -> bool {
            if unit != UNIT.registers {
                return false;
            }
            self.wrote.push(('r', offset, word));
            self.registers.insert(offset, word);
            let on = self.registers.get(&amdvi::register::CONTROL).unwrap_or(&0)
                & amdvi::control::VALUE
                == amdvi::control::VALUE;
            if offset == amdvi::register::COMMAND_TAIL && on && !self.deaf {
                let buffer = self.registers[&amdvi::register::COMMAND_BUFFER] & 0xf_ffff_ffff_f000;
                let mut head = *self
                    .registers
                    .get(&amdvi::register::COMMAND_HEAD)
                    .unwrap_or(&0);
                while head != word {
                    let first = self.memory[&(buffer + head)];
                    let second = self.memory[&(buffer + head + 8)];
                    // A wait that stores: kind 1, bit 0.
                    if first >> 60 == 1 && first & 1 == 1 && !self.mute {
                        self.pending.set(Some((first & 0xf_ffff_ffff_fff8, second)));
                    }
                    head = amdvi::next(head);
                }
                self.registers.insert(amdvi::register::COMMAND_HEAD, head);
            }
            true
        }
    }

    /// A unit the firmware left on is switched off whole and read
    /// back, before anything else of it is written; one that is off
    /// is not written at all.
    #[test]
    fn a_unit_the_firmware_left_on_goes_off_first_and_must_stay_off() {
        let mut io = Fake::default();
        assert_eq!(off(&mut io, UNIT.registers), Ok(false));
        assert!(io.wrote.is_empty());
        // On, with its logs and an interrupt enabled.
        io.registers.insert(amdvi::register::CONTROL, 0x100f);
        assert_eq!(off(&mut io, UNIT.registers), Ok(true));
        assert_eq!(io.wrote, [('r', amdvi::register::CONTROL, 0)]);
        // One that reads as on afterwards is not believed, whatever
        // else it reads.
        for sticky in [1, 0x1001, 4] {
            let mut io = Fake {
                sticky,
                ..Fake::default()
            };
            io.registers.insert(amdvi::register::CONTROL, 1);
            assert_eq!(
                off(&mut io, UNIT.registers),
                Err(Refused::StaysOn(sticky)),
                "{sticky:#x}"
            );
        }
        // No way to its registers.
        let mut io = Fake::default();
        assert_eq!(
            off(&mut io, UNIT.registers + 0x1000),
            Err(Refused::Register(amdvi::register::CONTROL))
        );
    }

    /// A unit switched off may still be reading a command or
    /// writing a log: it is waited for, for the looks it has, and no
    /// other register is written before it has stopped.
    #[test]
    fn a_unit_switched_off_is_waited_for_until_it_has_stopped() {
        let mut io = Fake::default();
        io.registers.insert(amdvi::register::CONTROL, 0x1005);
        io.winds_down.set(1000);
        assert_eq!(off(&mut io, UNIT.registers), Ok(true));
        assert_eq!(io.winds_down.get(), 0);
        assert_eq!(io.wrote, [('r', amdvi::register::CONTROL, 0)]);
        // One that was reading commands without translating goes off
        // the same way, and was not on.
        let mut io = Fake::default();
        io.registers.insert(amdvi::register::CONTROL, 0x1000);
        io.winds_down.set(3);
        assert_eq!(off(&mut io, UNIT.registers), Ok(false));
        assert_eq!(io.wrote, [('r', amdvi::register::CONTROL, 0)]);
        assert_eq!(io.winds_down.get(), 0);
        // One that never stops is given up after its looks, with what
        // it said last.
        let mut io = Fake::default();
        io.registers.insert(amdvi::register::CONTROL, 1);
        io.winds_down.set(u32::MAX);
        io.reads.set(0);
        assert_eq!(
            off(&mut io, UNIT.registers),
            Err(Refused::StillRuns(
                amdvi::status::COMMANDS_RUN | amdvi::status::EVENTS_RUN
            ))
        );
        assert_eq!(io.reads.get(), OFF_LOOKS + 2);
        // Each of the four marks alone holds it back.
        for bit in [3, 4, 7, 8] {
            let mut io = Fake::default();
            io.registers.insert(amdvi::register::STATUS, 1 << bit);
            assert_eq!(
                off(&mut io, UNIT.registers),
                Err(Refused::StillRuns(1 << bit)),
                "{bit}"
            );
        }
        // The marks of an interrupt or an overflow do not.
        let mut io = Fake::default();
        io.registers.insert(amdvi::register::STATUS, 0b111);
        assert_eq!(off(&mut io, UNIT.registers), Ok(false));
    }

    /// What the firmware left unread is seen before the unit goes
    /// off, and only on a unit that was doing something.
    #[test]
    fn events_the_firmware_left_unread_are_seen_before_the_unit_goes_off() {
        let mut io = Fake::default();
        io.registers.insert(amdvi::register::EVENT_HEAD, 0x10);
        io.registers.insert(amdvi::register::EVENT_TAIL, 0x40);
        assert_eq!(left_unread(&io, UNIT.registers), Ok(None));
        io.registers.insert(amdvi::register::CONTROL, 5);
        assert_eq!(left_unread(&io, UNIT.registers), Ok(Some((0x10, 0x40))));
        assert!(io.wrote.is_empty());
        io.registers.insert(amdvi::register::EVENT_HEAD, 0x40);
        assert_eq!(left_unread(&io, UNIT.registers), Ok(None));
        assert_eq!(
            left_unread(&io, UNIT.registers + 0x1000),
            Err(Refused::Register(amdvi::register::CONTROL))
        );
    }

    /// Every entry of the table is written, blocked, before the
    /// first register; the control register is the last write and is
    /// read back.
    #[test]
    fn a_unit_is_started_with_every_device_blocked_and_its_control_read_back() {
        let mut io = Fake::default();
        assert_eq!(start(&mut io, &UNIT), Ok(()));
        let first = io.wrote.iter().position(|w| w.0 == 'r').unwrap();
        assert_eq!(first, 65536 * 4 + 1);
        for (i, w) in io.wrote[..65536 * 4].iter().enumerate() {
            assert_eq!(
                *w,
                ('m', UNIT.table + 8 * i as u64, amdvi::blocked()[i % 4])
            );
        }
        assert_eq!(io.wrote[65536 * 4], ('m', UNIT.answer, 0));
        assert_eq!(
            io.wrote[first..],
            [
                ('r', amdvi::register::DEVICE_TABLE, UNIT.table | 0x1ff),
                (
                    'r',
                    amdvi::register::COMMAND_BUFFER,
                    UNIT.commands | 8 << 56
                ),
                ('r', amdvi::register::COMMAND_HEAD, 0),
                ('r', amdvi::register::COMMAND_TAIL, 0),
                ('r', amdvi::register::EXCLUSION_BASE, 0),
                ('r', amdvi::register::EXCLUSION_LIMIT, 0),
                ('r', amdvi::register::CONTROL, 0x1001),
            ]
        );
        // An exclusion range the firmware left in use, for every
        // device: gone before the unit is on.
        let mut io = Fake::default();
        io.registers
            .insert(amdvi::register::EXCLUSION_BASE, 0xc000_0003);
        io.registers
            .insert(amdvi::register::EXCLUSION_LIMIT, 0xcfff_f000);
        assert_eq!(start(&mut io, &UNIT), Ok(()));
        assert_eq!(io.registers[&amdvi::register::EXCLUSION_BASE], 0);
        assert_eq!(io.registers[&amdvi::register::EXCLUSION_LIMIT], 0);
        let at = |offset| {
            io.wrote
                .iter()
                .position(|w| *w == ('r', offset, 0))
                .unwrap()
        };
        let on = io
            .wrote
            .iter()
            .position(|w| w.0 == 'r' && w.1 == amdvi::register::CONTROL)
            .unwrap();
        assert!(at(amdvi::register::EXCLUSION_BASE) < on);
        // One that stays in use, either way, is no unit to switch
        // on: the control register is not written.
        for stays in [1, 2] {
            let mut io = Fake {
                excludes: stays,
                ..Fake::default()
            };
            assert_eq!(start(&mut io, &UNIT), Err(Refused::Exclusion(stays)));
            assert!(!io
                .wrote
                .iter()
                .any(|w| w.0 == 'r' && w.1 == amdvi::register::CONTROL));
        }
        // A control register that reads otherwise: with a bit more,
        // or without one that was written.
        let mut io = Fake {
            sticky: 4,
            ..Fake::default()
        };
        assert_eq!(start(&mut io, &UNIT), Err(Refused::Control(0x1005)));
        // Memory that is not whole pages: no register is written.
        for odd in [
            Unit {
                table: UNIT.table + 8,
                ..UNIT
            },
            Unit {
                commands: UNIT.commands + 0x800,
                ..UNIT
            },
        ] {
            let mut io = Fake::default();
            assert_eq!(start(&mut io, &odd), Err(Refused::Memory));
            assert!(io.wrote.is_empty());
        }
        // No way to its registers: after the table, at the first.
        let mut io = Fake::default();
        let elsewhere = Unit {
            registers: UNIT.registers + 0x8_0000,
            ..UNIT
        };
        assert_eq!(
            start(&mut io, &elsewhere),
            Err(Refused::Register(amdvi::register::DEVICE_TABLE))
        );
    }

    /// A unit that was just switched on is told to forget all it may
    /// hold from before: with the one command if it has it, else
    /// every device's entry and interrupt table and every domain.
    #[test]
    fn a_unit_just_switched_on_is_told_to_forget_all_it_held() {
        let said = |io: &Fake, from: usize| -> Vec<(u64, u64)> {
            let words: Vec<u64> = io.wrote[from..]
                .iter()
                .filter(|w| w.0 == 'm')
                .map(|w| w.2)
                .collect();
            words.chunks(2).map(|c| (c[0], c[1])).collect()
        };
        let mut io = Fake::default();
        io.registers
            .insert(amdvi::register::FEATURES, amdvi::HAS_FORGET_ALL);
        start(&mut io, &UNIT).unwrap();
        let from = io.wrote.len();
        assert_eq!(forget_all(&mut io, &UNIT), Ok(()));
        assert_eq!(said(&io, from), [(8 << 60, 0)]);

        // A unit without that command, whatever else it can do.
        let mut io = Fake::default();
        io.registers
            .insert(amdvi::register::FEATURES, !amdvi::HAS_FORGET_ALL);
        start(&mut io, &UNIT).unwrap();
        let from = io.wrote.len();
        assert_eq!(forget_all(&mut io, &UNIT), Ok(()));
        let said = said(&io, from);
        assert_eq!(said.len(), 3 << 16);
        for number in 0..=0xffffu64 {
            let at = 2 * number as usize;
            assert_eq!(said[at], (2 << 60 | number, 0));
            assert_eq!(said[at + 1], (5 << 60 | number, 0));
            assert_eq!(
                [said[(2 << 16) + number as usize]],
                [amdvi::invalidate_domain(number as u16)].map(|c| (c[0], c[1]))
            );
        }
        // One that takes no commands is found out here.
        let mut io = Fake {
            deaf: true,
            ..Fake::default()
        };
        start(&mut io, &UNIT).unwrap();
        assert_eq!(forget_all(&mut io, &UNIT), Err(Refused::CommandsFull));
    }

    /// The first wait is answered within its looks, or the unit is
    /// not used: one that reads no commands, one that reads them and
    /// answers nothing, and one that answers late are told apart
    /// from one that answers.
    #[test]
    fn the_first_wait_is_answered_in_its_time_or_the_unit_is_refused() {
        let mut io = Fake::default();
        start(&mut io, &UNIT).unwrap();
        assert_eq!(wait(&mut io, &UNIT, 1, 100), Ok(1));
        let asked = amdvi::completion_wait(UNIT.answer, 1).unwrap();
        let n = io.wrote.len();
        assert_eq!(
            io.wrote[n - 3..],
            [
                ('m', UNIT.commands, asked[0]),
                ('m', UNIT.commands + 8, asked[1]),
                ('r', amdvi::register::COMMAND_TAIL, 16),
            ]
        );
        // Late, but in time; then too late.
        io.slow.set(40);
        assert_eq!(wait(&mut io, &UNIT, 2, 100), Ok(41));
        io.slow.set(100);
        assert_eq!(wait(&mut io, &UNIT, 3, 100), Err(Refused::NoAnswer));
        // Reads commands, answers nothing.
        let mut io = Fake {
            mute: true,
            ..Fake::default()
        };
        start(&mut io, &UNIT).unwrap();
        assert_eq!(wait(&mut io, &UNIT, 1, 100), Err(Refused::NoAnswer));
        // Reads no commands: the first wait is not answered, and
        // when the buffer is full nothing is written over it.
        let mut io = Fake {
            deaf: true,
            ..Fake::default()
        };
        start(&mut io, &UNIT).unwrap();
        assert_eq!(wait(&mut io, &UNIT, 1, 100), Err(Refused::NoAnswer));
        for serial in 2..=255 {
            assert_eq!(wait(&mut io, &UNIT, serial, 1), Err(Refused::NoAnswer));
        }
        let before = io.wrote.len();
        io.reads.set(0);
        assert_eq!(wait(&mut io, &UNIT, 256, 1), Err(Refused::CommandsFull));
        assert_eq!(io.wrote.len(), before);
        // Given up after the looks it has, and no later.
        assert_eq!(io.reads.get(), COMMAND_SPINS + 1);
        // An answer word the unit cannot be told of.
        let mut io = Fake::default();
        let odd = Unit {
            answer: UNIT.answer + 4,
            ..UNIT
        };
        assert_eq!(wait(&mut io, &odd, 1, 1), Err(Refused::Memory));
    }
}
