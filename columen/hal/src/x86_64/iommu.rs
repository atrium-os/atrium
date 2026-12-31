//! Driving one AMD IOMMU: which register is written when (hardware
//! layer design §5e, H5-1). The values are `amdvi`'s; here is their
//! order, over a trait, so that the order runs under test on a host
//! and is the same at boot and afterwards.

use crate::x86_64::amdvi;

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
    /// Its event log: [`amdvi::EVENT_LOG_BYTES`] of the hardware
    /// layer's own memory.
    pub events: u64,
    /// Four words where what its log said is counted ([`Seen`]).
    pub seen: u64,
    /// It cannot interrupt for its log: what it refuses is found by
    /// whoever asks ([`Noted::answer`] says so).
    pub silent: bool,
    /// How often its interrupt may come for long: once in this many
    /// counts of the time counter ([`spent`]).
    pub every: u64,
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
    /// Its log says a fault of its own: the code, and the address
    /// the event names.
    Fault(u8, u64),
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
    let (Some(table), Some(commands), Some(events)) = (
        amdvi::device_table(unit.table),
        amdvi::command_buffer(unit.commands),
        amdvi::event_log(unit.events),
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
    // The log begins empty, with nothing counted, and the unit
    // writes it from its beginning: where the firmware's reader and
    // the unit's writer stood is not kept (review finding C-H5-7),
    // nor a mark of an overflow that was the firmware's.
    let mut word = unit.events;
    for _ in 0..amdvi::EVENT_LOG_BYTES / 8 {
        io.store(word, 0);
        word = word.wrapping_add(8);
    }
    for n in 0..Seen::WORDS {
        io.store(unit.seen.wrapping_add(n.wrapping_mul(8)), 0);
    }
    io.store(allowed_at(unit), 0);
    let registers = unit.registers;
    write(io, registers, amdvi::register::EVENT_LOG, events)?;
    write(io, registers, amdvi::register::EVENT_HEAD, 0)?;
    write(io, registers, amdvi::register::EVENT_TAIL, 0)?;
    write(
        io,
        registers,
        amdvi::register::STATUS,
        amdvi::status::OVERFLOW | amdvi::status::EVENT_INTERRUPT,
    )?;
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

/// What a unit's log has said since the unit was started, counted in
/// the five words at [`Unit::seen`]. The counts stop at the most a
/// word holds.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Seen {
    /// Accesses of devices that were refused.
    pub refused: u64,
    /// Requests of devices that no device may make.
    pub devices: u64,
    /// Events of a code this code does not know.
    pub unknown: u64,
    /// How often the log was full and events were lost.
    pub overflows: u64,
    /// How many looks at the unit's read pointer found its command
    /// buffer full before there was room: nought on a unit that
    /// reads what it is told.
    pub waited: u64,
}

impl Seen {
    /// How many words are kept.
    pub const WORDS: u64 = 5;

    /// The counts of a unit.
    #[must_use]
    pub fn of(io: &impl Io, unit: &Unit) -> Seen {
        Seen::read(unit, |at| io.load(at))
    }

    /// The counts of a unit, by whatever loads a word of the
    /// hardware layer's memory.
    #[must_use]
    pub fn read(unit: &Unit, load: impl Fn(u64) -> u64) -> Seen {
        let word = |n: u64| load(unit.seen.wrapping_add(n.wrapping_mul(8)));
        Seen {
            refused: word(0),
            devices: word(1),
            unknown: word(2),
            overflows: word(3),
            waited: word(4),
        }
    }

    fn keep(self, io: &mut impl Io, unit: &Unit) {
        let words = [
            self.refused,
            self.devices,
            self.unknown,
            self.overflows,
            self.waited,
        ];
        for (n, word) in (0u64..).zip(words) {
            io.store(unit.seen.wrapping_add(n.wrapping_mul(8)), word);
        }
    }
}

/// The most events a look at a unit's log on the way of a call
/// reads: the others wait for the next look, and for a log that is
/// full the unit says so and they are lost, which is counted. A device
/// that is refused as fast as it can ask costs the call this much and
/// no more.
pub const MOST_EVENTS: u32 = 32;
/// The most the unit's own interrupt reads, and a look that is to
/// leave nothing behind: all there can be when it begins.
pub const WHOLE_LOG: u32 = 1 << amdvi::EVENT_ENTRIES_BITS;

/// Read what a unit has written to its log since the last look, at
/// most `most` events, and hand each to `said` after it is
/// counted, and noted for its group where `tables` says the groups'
/// interrupt tables are. How many were read.
///
/// A log that was full is counted and started again once it has been
/// read to its end: that is never an error, a device can cause it at
/// will. An event of the unit's own ([`amdvi::Kind::Unit`]) is one:
/// the first is returned, and the reader stays on it.
///
/// # Errors
/// [`Refused::Fault`]; [`Refused::Register`]; [`Refused::StillRuns`]
/// and [`Refused::Control`] for a log that does not start again.
pub fn events(
    io: &mut impl Io,
    unit: &Unit,
    most: u32,
    tables: Option<u64>,
    mut said: impl FnMut(amdvi::Event),
) -> Result<u32, Refused> {
    let inside = amdvi::EVENT_LOG_BYTES.wrapping_sub(amdvi::EVENT_BYTES);
    // Where the unit writes is the unit's word: only as an offset
    // into the log, whatever else it has set.
    let tail = read(io, unit.registers, amdvi::register::EVENT_TAIL)? & inside;
    let begun = read(io, unit.registers, amdvi::register::EVENT_HEAD)? & inside;
    let mut head = begun;
    let before = Seen::of(io, unit);
    let mut seen = before;
    let mut count = 0u32;
    let mut fault = None;
    while head != tail && count < most {
        let at = unit.events.wrapping_add(head);
        let event = amdvi::event([io.load(at), io.load(at.wrapping_add(8))]);
        let counted = match event.kind {
            amdvi::Kind::Refused => &mut seen.refused,
            amdvi::Kind::Device => &mut seen.devices,
            amdvi::Kind::Unknown => &mut seen.unknown,
            amdvi::Kind::Unit => {
                fault = Some(Refused::Fault(event.code, event.address));
                break;
            }
        };
        *counted = counted.saturating_add(1);
        if let Some(base) = tables {
            note(io, unit, base, &event);
        }
        said(event);
        count = count.saturating_add(1);
        head = amdvi::next_event(head);
    }
    if head != begun {
        write(io, unit.registers, amdvi::register::EVENT_HEAD, head)?;
    }
    let status = read(io, unit.registers, amdvi::register::STATUS)?;
    let full = status & amdvi::status::OVERFLOW != 0;
    if full && head == tail && fault.is_none() {
        seen.overflows = seen.overflows.saturating_add(1);
        seen.keep(io, unit);
        restart(io, unit)?;
        if let Some(places) = tables.and_then(|base| base.checked_add(NOTED)) {
            lost(io, places);
        }
    } else if seen != before {
        seen.keep(io, unit);
    }
    match fault {
        Some(fault) => Err(fault),
        None => Ok(count),
    }
}

/// Note a refused access for its group, whose interrupt table is one
/// of those at `base` with the places for what is noted after them. A
/// refused interrupt is noted for nobody.
fn note(io: &mut impl Io, unit: &Unit, base: u64, event: &amdvi::Event) {
    if event.kind != amdvi::Kind::Refused || event.interrupt {
        return;
    }
    let group = group_of(io, unit, event.device, base);
    let Some((group, places)) = group.zip(base.checked_add(NOTED)) else {
        return;
    };
    let was = Noted::read(io, places, group);
    if was.told {
        was.with(event).keep(io, places, group);
    }
}

/// A log was full and events are lost, nobody knows whose: every
/// group that somebody hears may have had one, and is told so.
fn lost(io: &mut impl Io, places: u64) {
    for group in 0..=u16::MAX {
        if u64::from(group) >= Noted::MOST {
            break;
        }
        let was = Noted::read(io, places, group);
        if was.told {
            let now = Noted {
                news: true,
                lost: true,
                ..was
            };
            now.keep(io, places, group);
        }
    }
}

/// Take away a unit's mark that it owes an interrupt for its log: the
/// next event sends another. Whether the mark was there.
///
/// # Errors
/// [`Refused::Register`].
pub fn spoken(io: &mut impl Io, unit: &Unit) -> Result<bool, Refused> {
    let mark = amdvi::status::EVENT_INTERRUPT;
    let was = read(io, unit.registers, amdvi::register::STATUS)?;
    write(io, unit.registers, amdvi::register::STATUS, mark)?;
    Ok(was & mark != 0)
}

/// How many interrupts of a unit's may come at once. Beyond that one
/// may come in every [`Unit::every`] counts ([`spent`]).
pub const MOST_AT_ONCE: u64 = 32;

/// Set in the word at [`allowed_at`]: the unit is not let interrupt.
/// The time counter does not get there in centuries.
const HUSHED: u64 = 1 << 63;

/// Where it is kept, after what is counted of the unit's log, until
/// when its interrupts have used what they may.
fn allowed_at(unit: &Unit) -> u64 {
    unit.seen.wrapping_add(Seen::WORDS.wrapping_mul(8))
}

/// Whether a unit is not let interrupt at present: it did too often.
pub fn hushed(io: &impl Io, unit: &Unit) -> bool {
    io.load(allowed_at(unit)) & HUSHED != 0
}

/// The control register of a unit that runs: with its own interrupt,
/// or without for one that is [`hushed`].
fn control(io: &impl Io, unit: &Unit) -> u64 {
    match hushed(io, unit) {
        true => amdvi::control::VALUE & !amdvi::control::EVENT_INTERRUPT,
        false => amdvi::control::VALUE,
    }
}

/// The unit interrupted, at `now`. A device can cause that at will,
/// and what it costs is charged to nobody: so it is bounded by time,
/// whoever is told and whatever they answer. Each interrupt uses
/// [`Unit::every`] counts of what the unit may, and time gives that
/// back. When [`MOST_AT_ONCE`] are used the unit's interrupt goes off,
/// and every group that is heard is told that it may have missed
/// something; [`speak`] turns it on. `tables` as for [`events`].
///
/// # Errors
/// [`Refused::Register`].
pub fn spent(io: &mut impl Io, unit: &Unit, tables: Option<u64>, now: u64) -> Result<(), Refused> {
    if hushed(io, unit) {
        // One that was on its way when it was switched off.
        return Ok(());
    }
    let until = io
        .load(allowed_at(unit))
        .max(now)
        .saturating_add(unit.every)
        .min(HUSHED.wrapping_sub(1));
    if until < now.saturating_add(unit.every.saturating_mul(MOST_AT_ONCE)) {
        io.store(allowed_at(unit), until);
        return Ok(());
    }
    io.store(allowed_at(unit), until | HUSHED);
    let word = control(io, unit);
    write(io, unit.registers, amdvi::register::CONTROL, word)?;
    if let Some(places) = tables.and_then(|base| base.checked_add(NOTED)) {
        lost(io, places);
    }
    Ok(())
}

/// Somebody asks, or begins to hear, at `now`: a unit that was not let
/// interrupt is again once time has given back all it had used, and
/// not before.
///
/// # Errors
/// [`Refused::Register`].
pub fn speak(io: &mut impl Io, unit: &Unit, now: u64) -> Result<(), Refused> {
    if !hushed(io, unit) || io.load(allowed_at(unit)) & !HUSHED > now {
        return Ok(());
    }
    io.store(allowed_at(unit), 0);
    // What was logged meanwhile left its mark, and a unit interrupts
    // when the mark appears.
    spoken(io, unit)?;
    let word = control(io, unit);
    write(io, unit.registers, amdvi::register::CONTROL, word)
}

/// Start a log again that was full: the unit stopped writing it
/// when it lost an event. Switched off, the mark of the overflow
/// taken away, switched on, and the control register read back.
fn restart(io: &mut impl Io, unit: &Unit) -> Result<(), Refused> {
    let registers = unit.registers;
    let with = control(io, unit);
    let without = with & !amdvi::control::EVENTS;
    write(io, registers, amdvi::register::CONTROL, without)?;
    let mut looks = 0u32;
    loop {
        let status = read(io, registers, amdvi::register::STATUS)?;
        if status & amdvi::status::EVENTS_RUN == 0 {
            break;
        }
        looks = looks.saturating_add(1);
        if looks >= OFF_LOOKS {
            return Err(Refused::StillRuns(status));
        }
    }
    write(
        io,
        registers,
        amdvi::register::STATUS,
        amdvi::status::OVERFLOW | amdvi::status::EVENT_INTERRUPT,
    )?;
    write(io, registers, amdvi::register::CONTROL, with)?;
    match read(io, registers, amdvi::register::CONTROL)? {
        same if same == with => Ok(()),
        other => Err(Refused::Control(other)),
    }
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

/// Whether the unit's log is to say what it refuses the device it
/// knows as `id`: the second word of the device's entry is written
/// again with that alone changed, and the unit told to read it. What
/// the unit does before it has read it is as before.
///
/// # Errors
/// [`Refused::Memory`]; else as [`command`].
pub fn tell(io: &mut impl Io, unit: &Unit, id: u16, told: bool) -> Result<(), Refused> {
    let at = u64::from(id)
        .checked_mul(amdvi::ENTRY_BYTES)
        .and_then(|offset| unit.table.checked_add(offset))
        .and_then(|at| at.checked_add(8))
        .ok_or(Refused::Memory)?;
    let word = amdvi::second(io.load(at), told);
    io.store(at, word);
    command(io, unit, amdvi::invalidate_entry(id))
}

/// The group of the device a unit knows as `id`, by the interrupt
/// table its entry names, among the tables at `base`: the kernel
/// wrote that word at boot and never again. `None` for a device of no
/// group that is given out.
pub fn group_of(io: &impl Io, unit: &Unit, id: u16, base: u64) -> Option<u16> {
    let third = u64::from(id)
        .checked_mul(amdvi::ENTRY_BYTES)
        .and_then(|offset| unit.table.checked_add(offset))?
        .checked_add(16)?;
    let table = amdvi::table_named(io.load(third));
    let offset = table.checked_sub(base)?;
    let group = u16::try_from(offset / amdvi::INTERRUPT_TABLE_BYTES).ok()?;
    (interrupt_table(base, group) == Some(table) && u64::from(group) < Noted::MOST).then_some(group)
}

/// Where what is noted of the groups is, from where their interrupt
/// tables are.
pub const NOTED: u64 = Noted::MOST * amdvi::INTERRUPT_TABLE_BYTES;

/// What the log said of a group and nobody has asked for yet (kernel
/// spec §7.5): four words in memory the boot leaves for them, one
/// set for each group.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Noted {
    /// Somebody hears it: the log says what this group is refused.
    pub told: bool,
    /// Something was noted since the kernel last looked.
    pub news: bool,
    /// A log was full since the last question: there may have been
    /// more than were noted.
    pub lost: bool,
    /// How many refused accesses were noted since the last question.
    pub count: u32,
    /// The last one's: the number the unit knows the function by.
    pub function: u16,
    /// It was a write.
    pub write: bool,
    /// The address the function asked for.
    pub address: u64,
    /// The address that goes with the last answer: the holder asks
    /// for it with a second call, and what is noted in between does
    /// not change it.
    pub answered: u64,
}

impl Noted {
    /// The most groups there are places for.
    pub const MOST: u64 = 256;
    const WORDS: u64 = 4;
    /// The memory for all of them.
    pub const BYTES: u64 = Self::MOST * Self::WORDS * 8;
    const TOLD: u64 = 1 << 63;
    const NEWS: u64 = 1 << 62;
    const LOST: u64 = 1 << 61;
    const WRITE: u64 = 1 << 16;

    fn place(base: u64, group: u16) -> Option<u64> {
        let n = Some(u64::from(group)).filter(|n| *n < Self::MOST)?;
        base.checked_add(n.checked_mul(Self::WORDS * 8)?)
    }

    /// What is noted of a group, in the memory at `base`. Nothing for
    /// a group there is no place for.
    #[must_use]
    pub fn read(io: &impl Io, base: u64, group: u16) -> Noted {
        let Some(at) = Self::place(base, group) else {
            return Noted::default();
        };
        let (first, second) = (io.load(at), io.load(at.wrapping_add(8)));
        Noted {
            told: first & Self::TOLD != 0,
            news: first & Self::NEWS != 0,
            lost: first & Self::LOST != 0,
            count: u32::try_from(first & 0xffff_ffff).unwrap_or(0),
            function: u16::try_from(second & 0xffff).unwrap_or(0),
            write: second & Self::WRITE != 0,
            address: io.load(at.wrapping_add(16)),
            answered: io.load(at.wrapping_add(24)),
        }
    }

    /// Keep it.
    pub fn keep(self, io: &mut impl Io, base: u64, group: u16) {
        let Some(at) = Self::place(base, group) else {
            return;
        };
        let flag = |on: bool, bit: u64| if on { bit } else { 0 };
        let first = flag(self.told, Self::TOLD)
            | flag(self.news, Self::NEWS)
            | flag(self.lost, Self::LOST)
            | u64::from(self.count);
        io.store(at, first);
        let second = u64::from(self.function) | flag(self.write, Self::WRITE);
        io.store(at.wrapping_add(8), second);
        io.store(at.wrapping_add(16), self.address);
        io.store(at.wrapping_add(24), self.answered);
    }

    /// The answer to the holder's question
    /// ([`columen_abi::refused`]). `silent`: a unit of the group's
    /// cannot interrupt.
    #[must_use]
    pub fn answer(self, silent: bool) -> u64 {
        use columen_abi::refused::{FUNCTION_SHIFT, LOST, SILENT, WRITE};
        let flag = |on: bool, bit: u64| if on { bit } else { 0 };
        u64::from(self.count)
            | u64::from(self.function) << FUNCTION_SHIFT
            | flag(self.write, WRITE)
            | flag(self.lost, LOST)
            | flag(silent, SILENT)
    }

    /// One more, if somebody hears it.
    #[must_use]
    pub fn with(self, event: &amdvi::Event) -> Noted {
        if !self.told {
            return self;
        }
        Noted {
            told: true,
            news: true,
            lost: self.lost,
            count: self.count.saturating_add(1),
            function: event.device,
            write: event.write,
            address: event.address,
            answered: self.answered,
        }
    }
}

/// Where the interrupt table of a group is, among the tables at
/// `base`: one after the other, by the group's number.
#[must_use]
pub fn interrupt_table(base: u64, group: u16) -> Option<u64> {
    u64::from(group)
        .checked_mul(amdvi::INTERRUPT_TABLE_BYTES)
        .and_then(|offset| base.checked_add(offset))
}

/// Have the interrupts of the device a unit knows as `id` looked up
/// in the table at `table`, which refuses every one of them when
/// this is called: the third word of the device's entry is written,
/// and the unit told to read the entry and the table again. The
/// caller waits for the unit.
///
/// # Errors
/// [`Refused::Memory`] for a table the word cannot name; else as
/// [`command`].
pub fn look_up_interrupts(
    io: &mut impl Io,
    unit: &Unit,
    id: u16,
    table: u64,
) -> Result<(), Refused> {
    let third = u64::from(id)
        .checked_mul(amdvi::ENTRY_BYTES)
        .and_then(|offset| unit.table.checked_add(offset))
        .and_then(|at| at.checked_add(16))
        .ok_or(Refused::Memory)?;
    let word = amdvi::looked_up(table).ok_or(Refused::Memory)?;
    io.store(third, word);
    command(io, unit, amdvi::invalidate_entry(id))?;
    command(io, unit, amdvi::invalidate_interrupts(id))
}

/// Write entry `index` of the interrupt table at `table`. Two
/// entries share a word of memory; the other is written back as it
/// was read, in the same store, and only one core writes a table at
/// a time (the kernel's lock). `false`, and nothing written, for an
/// index beyond the table.
pub fn set_interrupt(io: &mut impl Io, table: u64, index: u8, entry: u32) -> bool {
    if u64::from(index) >> amdvi::INTERRUPT_ENTRIES_BITS != 0 {
        return false;
    }
    let Some(at) = table.checked_add(u64::from(index / 2).saturating_mul(8)) else {
        return false;
    };
    let was = io.load(at);
    let word = if index.is_multiple_of(2) {
        was & !0xffff_ffff | u64::from(entry)
    } else {
        was & 0xffff_ffff | u64::from(entry) << 32
    };
    io.store(at, word);
    true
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
    if spins != 0 {
        let mut seen = Seen::of(io, unit);
        seen.waited = seen.waited.saturating_add(u64::from(spins));
        seen.keep(io, unit);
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
        events: 0x7020_2000,
        seen: 0x7020_1100,
        silent: false,
        every: 1000,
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
        /// How many looks at the read pointer pass before a unit
        /// that reads no commands has read them all.
        wakes: std::cell::Cell<u32>,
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
                } else if offset == amdvi::register::COMMAND_HEAD && self.wakes.get() > 0 {
                    self.wakes.set(self.wakes.get() - 1);
                    if self.wakes.get() == 0 {
                        *self
                            .registers
                            .get(&amdvi::register::COMMAND_TAIL)
                            .unwrap_or(&0)
                    } else {
                        word
                    }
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
            if offset == amdvi::register::STATUS {
                // Written as one to clear.
                let now = *self.registers.get(&offset).unwrap_or(&0);
                self.registers.insert(offset, now & !word);
                return true;
            }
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
        for sticky in [1, 0x1009, 4] {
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
        io.registers.insert(amdvi::register::CONTROL, 0x100d);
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
        // The table, the answer word, the log's page and the counts.
        assert_eq!(first, 65536 * 4 + 1 + 512 + 6);
        for (i, w) in io.wrote[..65536 * 4].iter().enumerate() {
            assert_eq!(
                *w,
                ('m', UNIT.table + 8 * i as u64, amdvi::blocked()[i % 4])
            );
        }
        assert_eq!(io.wrote[65536 * 4], ('m', UNIT.answer, 0));
        for (i, w) in io.wrote[65536 * 4 + 1..][..512].iter().enumerate() {
            assert_eq!(*w, ('m', UNIT.events + 8 * i as u64, 0));
        }
        for (i, w) in io.wrote[65536 * 4 + 513..first].iter().enumerate() {
            assert_eq!(*w, ('m', UNIT.seen + 8 * i as u64, 0));
        }
        assert_eq!(
            io.wrote[first..],
            [
                // The log is the kernel's, empty and with no mark of
                // an overflow, before the unit is on.
                ('r', amdvi::register::EVENT_LOG, UNIT.events | 8 << 56),
                ('r', amdvi::register::EVENT_HEAD, 0),
                ('r', amdvi::register::EVENT_TAIL, 0),
                ('r', amdvi::register::STATUS, 3),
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
                ('r', amdvi::register::CONTROL, 0x100d),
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
            sticky: 0x10,
            ..Fake::default()
        };
        assert_eq!(start(&mut io, &UNIT), Err(Refused::Control(0x101d)));
        // Memory that is not whole pages: no register is written.
        for odd in [
            Unit {
                table: UNIT.table + 8,
                ..UNIT
            },
            Unit {
                events: UNIT.events + 16,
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
            Err(Refused::Register(amdvi::register::EVENT_LOG))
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
        assert_eq!(Seen::of(&io, &UNIT).waited, 0);
        // A unit that reads on at the fourth look: the command is
        // written then, and the three looks that found no room are
        // counted.
        io.wakes.set(4);
        assert_eq!(command(&mut io, &UNIT, amdvi::invalidate_domain(1)), Ok(()));
        assert_eq!(Seen::of(&io, &UNIT).waited, 3);
        // An answer word the unit cannot be told of.
        let mut io = Fake::default();
        let odd = Unit {
            answer: UNIT.answer + 4,
            ..UNIT
        };
        assert_eq!(wait(&mut io, &odd, 1, 1), Err(Refused::Memory));
    }

    /// Put an event where the unit writes next, as a unit does.
    fn log(io: &mut Fake, code: u64, device: u16, address: u64) {
        let tail = *io.registers.get(&amdvi::register::EVENT_TAIL).unwrap_or(&0);
        io.memory
            .insert(UNIT.events + tail, code << 60 | u64::from(device));
        io.memory.insert(UNIT.events + tail + 8, address);
        io.registers
            .insert(amdvi::register::EVENT_TAIL, amdvi::next_event(tail));
    }

    fn polled(io: &mut Fake) -> (Result<u32, Refused>, Vec<amdvi::Event>) {
        let mut said = Vec::new();
        let read = events(io, &UNIT, MOST_EVENTS, None, |e| said.push(e));
        (read, said)
    }

    /// The log is read from where the reader stood to where the unit
    /// writes, each event counted by whose doing it is and by nothing
    /// else of it, and the unit told how far it was read (hardware
    /// layer design H5-10).
    #[test]
    fn what_a_unit_logged_is_read_counted_by_kind_and_given_back() {
        let mut io = Fake::default();
        assert_eq!(start(&mut io, &UNIT), Ok(()));
        // Nothing logged: nothing read, no register written.
        let before = io.wrote.iter().filter(|w| w.0 == 'r').count();
        assert_eq!(polled(&mut io), (Ok(0), Vec::new()));
        assert_eq!(io.wrote.iter().filter(|w| w.0 == 'r').count(), before);
        assert_eq!(Seen::of(&io, &UNIT), Seen::default());
        // A refused write, a request no device may make, and codes
        // nobody knows, with every other bit of the words set.
        log(&mut io, 2, 0x00a0, 0xdead_b000);
        log(&mut io, 8, 0x0123, 0);
        io.memory.insert(UNIT.events + 0x20, 0x0fff_ffff_ffff_0007);
        io.memory.insert(UNIT.events + 0x28, u64::MAX);
        io.registers.insert(amdvi::register::EVENT_TAIL, 0x30);
        log(&mut io, 0xd, 7, 5);
        let (read, said) = polled(&mut io);
        assert_eq!(read, Ok(4));
        let kinds: Vec<_> = said.iter().map(|e| (e.kind, e.code, e.device)).collect();
        assert_eq!(
            kinds,
            [
                (amdvi::Kind::Refused, 2, 0xa0),
                (amdvi::Kind::Device, 8, 0x123),
                (amdvi::Kind::Unknown, 0, 7),
                (amdvi::Kind::Unknown, 0xd, 7),
            ]
        );
        assert_eq!(said[0].address, 0xdead_b000);
        assert_eq!(io.registers[&amdvi::register::EVENT_HEAD], 0x40);
        assert_eq!(
            Seen::of(&io, &UNIT),
            Seen {
                refused: 1,
                devices: 1,
                unknown: 2,
                overflows: 0,
                waited: 0,
            }
        );
        // Read once: the next look finds nothing.
        assert_eq!(polled(&mut io), (Ok(0), Vec::new()));
    }

    /// One look reads so many events and no more, whatever the unit
    /// says of where it writes; the log goes round its end.
    #[test]
    fn one_look_at_a_log_is_bounded_and_the_log_goes_round() {
        let mut io = Fake::default();
        assert_eq!(start(&mut io, &UNIT), Ok(()));
        for n in 0..255u16 {
            log(&mut io, 2, n, u64::from(n) << 12);
        }
        let mut all = Vec::new();
        for look in 0..8 {
            let (read, said) = polled(&mut io);
            let most = if look == 7 { 255 - 7 * 32 } else { 32 };
            assert_eq!(read, Ok(most));
            all.extend(said.iter().map(|e| e.device));
        }
        assert_eq!(all, (0..255).collect::<Vec<u16>>());
        assert_eq!(io.registers[&amdvi::register::EVENT_HEAD], 0xff0);
        // Round the end.
        log(&mut io, 2, 0x300, 0);
        log(&mut io, 2, 0x301, 0);
        assert_eq!(io.registers[&amdvi::register::EVENT_TAIL], 0x10);
        let (read, said) = polled(&mut io);
        assert_eq!(read, Ok(2));
        assert_eq!(said[1].device, 0x301);
        assert_eq!(io.registers[&amdvi::register::EVENT_HEAD], 0x10);
        assert_eq!(Seen::of(&io, &UNIT).refused, 257);
        // A unit that says it writes somewhere that is no event's
        // place, or beyond the log: only what is inside the log and
        // on an event's boundary is used.
        io.registers
            .insert(amdvi::register::EVENT_TAIL, 0xffff_ffff_ffff_f03f);
        let (read, _) = polled(&mut io);
        assert_eq!(read, Ok(2));
        assert_eq!(io.registers[&amdvi::register::EVENT_HEAD], 0x30);
        // Every word that was loaded was the log's or the counts'.
        // (The fake keeps nothing else.)
        for at in io.memory.keys() {
            assert!(
                (UNIT.table..UNIT.table + amdvi::TABLE_BYTES).contains(at)
                    || *at == UNIT.answer
                    || (UNIT.events..UNIT.events + 4096).contains(at)
                    || (UNIT.seen..UNIT.seen + 48).contains(at),
                "{at:#x}"
            );
        }
    }

    /// A log that was full is counted and started again once it has
    /// been read to its end; that is never an error, since a device
    /// can fill the log at will.
    #[test]
    fn a_full_log_is_counted_and_started_again_and_is_no_error() {
        let mut io = Fake::default();
        assert_eq!(start(&mut io, &UNIT), Ok(()));
        for n in 0..40u16 {
            log(&mut io, 2, n, 0);
        }
        io.registers.insert(amdvi::register::STATUS, 1);
        // Not yet at its end: read on, the mark stays.
        io.wrote.clear();
        assert_eq!(polled(&mut io).0, Ok(32));
        assert_eq!(Seen::of(&io, &UNIT).overflows, 0);
        assert!(!io
            .wrote
            .iter()
            .any(|w| w.0 == 'r' && w.1 != amdvi::register::EVENT_HEAD));
        // At its end: off, the mark cleared, on, read back.
        io.wrote.clear();
        assert_eq!(polled(&mut io).0, Ok(8));
        assert_eq!(Seen::of(&io, &UNIT).overflows, 1);
        let registers: Vec<_> = io.wrote.iter().filter(|w| w.0 == 'r').copied().collect();
        assert_eq!(
            registers,
            [
                ('r', amdvi::register::EVENT_HEAD, 40 * 16),
                ('r', amdvi::register::CONTROL, 0x1009),
                ('r', amdvi::register::STATUS, 3),
                ('r', amdvi::register::CONTROL, 0x100d),
            ]
        );
        // A log that goes on being written when it is switched off,
        // and a control register that does not read as written: the
        // unit is not as set.
        io.registers.insert(amdvi::register::STATUS, 1);
        io.winds_down.set(u32::MAX);
        assert!(matches!(polled(&mut io).0, Err(Refused::StillRuns(_))));
        io.winds_down.set(0);
        io.registers.insert(amdvi::register::STATUS, 1);
        io.sticky = 0x10;
        assert_eq!(polled(&mut io).0, Err(Refused::Control(0x101d)));
    }

    /// Nothing a device can cause is ever an error: every code a
    /// device's doing gives, and every code nobody knows, in any
    /// number, with a full log besides. The unit goes on translating
    /// throughout: nothing written to its control register clears
    /// the bit that has it on, and one look starts a log again at
    /// most once.
    #[test]
    fn nothing_a_device_can_cause_stops_the_unit_or_the_machine() {
        let mut io = Fake::default();
        assert_eq!(start(&mut io, &UNIT), Ok(()));
        io.wrote.clear();
        for round in 0..20u16 {
            for code in [2u64, 8, 9, 0, 0xa, 0xb, 0xc, 0xd, 0xe, 0xf] {
                log(&mut io, code, round, u64::MAX);
            }
            io.registers.insert(amdvi::register::STATUS, 1);
            for _ in 0..4 {
                assert!(polled(&mut io).0.is_ok());
            }
        }
        let seen = Seen::of(&io, &UNIT);
        assert_eq!((seen.refused, seen.devices, seen.unknown), (20, 40, 140));
        assert_eq!(seen.overflows, 20);
        let control: Vec<u64> = io
            .wrote
            .iter()
            .filter(|w| w.0 == 'r' && w.1 == amdvi::register::CONTROL)
            .map(|w| w.2)
            .collect();
        // Off and on once for each time it was full, and the unit
        // itself on in every word written.
        assert_eq!(control.len(), 40);
        assert!(control.iter().all(|word| word & amdvi::control::ON != 0));
    }

    /// An event of the unit's own stops the reading there, and is
    /// what the look returns: each of the codes that are.
    #[test]
    fn a_fault_of_the_units_own_is_returned_and_nothing_after_it_is_read() {
        for code in [1u8, 3, 4, 5, 6, 7] {
            let mut io = Fake::default();
            assert_eq!(start(&mut io, &UNIT), Ok(()));
            log(&mut io, 2, 9, 0);
            log(&mut io, u64::from(code), 0, 0x7000_0040);
            log(&mut io, 2, 9, 0);
            let (read, said) = polled(&mut io);
            assert_eq!(read, Err(Refused::Fault(code, 0x7000_0040)), "{code}");
            assert_eq!(said.len(), 1);
            assert_eq!(Seen::of(&io, &UNIT).refused, 1);
            // The reader stays on it.
            assert_eq!(io.registers[&amdvi::register::EVENT_HEAD], 0x10);
            assert_eq!(polled(&mut io).0, Err(Refused::Fault(code, 0x7000_0040)));
        }
    }
}
