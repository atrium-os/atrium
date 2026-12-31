//! A group's wires on the GICv3 (the lines design,
//! `docs/spec/columen-lines.md` §3; its step 2): what the distributor is
//! told when a line is switched on for a handler, switched off by its
//! arrival or by unbinding, and how its interrupt is ended. The
//! architecture crate writes it; nothing here touches a register.
//!
//! The CPU interface runs with `EOImode = 1`: `ICC_EOIR1_EL1` drops the
//! priority and nothing more, and the interrupt stays active until it
//! is deactivated. Everything that is not a line held off is
//! deactivated at once, by the core that took it (`ICC_DIR_EL1`). A
//! line that arrived is *held*: left active, so the GIC gives it to
//! nobody, until `Ack` deactivates it at the distributor
//! (`GICD_ICACTIVER`), which any core may write. Off by unbinding is
//! the enable bit, which holds once `GICD_CTLR.RWP` says so
//! ([`Step::Settle`]).
//!
//! The one order that must be right (L-5) is [`ARRIVAL`]'s: the line
//! is held before its end is told, or the end deactivates it and a
//! level that is still up comes again at once.
//!
//! Register layouts: Arm GIC architecture specification (IHI 0069),
//! chapter 12.9 (`GICD_ISENABLER<n>` to `GICD_IROUTER<n>`).

use super::gic::{Write, FIRST_SHARED, SHARED_END};

/// `GICD_ISENABLER<n>`: a bit set switches its interrupt on.
pub const GICD_ISENABLER: u64 = 0x0100;
/// `GICD_ICENABLER<n>`: a bit set switches it off, once `RWP` is clear.
pub const GICD_ICENABLER: u64 = 0x0180;
/// `GICD_ICPENDR<n>`: a bit set clears what is pending.
pub const GICD_ICPENDR: u64 = 0x0280;
/// `GICD_ICACTIVER<n>`: a bit set deactivates it.
pub const GICD_ICACTIVER: u64 = 0x0380;
/// `GICD_ICFGR<n>`: two bits an interrupt, the upper one set for an edge.
pub const GICD_ICFGR: u64 = 0x0c00;
/// `GICD_IROUTER<n>`, 64 bits an interrupt.
pub const GICD_IROUTER: u64 = 0x6000;
/// `ICC_CTLR_EL1` with `EOImode` (bit 1): the drop of priority and the
/// deactivation apart.
pub const CTLR_EOI_APART: u64 = 1 << 1;

/// How many shared interrupts there can be, and so lines.
pub const SPIS: usize = 988;
const _: () = assert!(SHARED_END - FIRST_SHARED == 988);

/// Which way a line raises its interrupt. The description says it, never
/// a caller (L-1). The GIC takes a level that is high and an edge that
/// rises; a board whose wire is the other way round says so and is
/// refused, for it would need an inverter the kernel cannot see.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Up until the driver has seen to the device.
    Level,
    /// An event: the controller remembers one while the line is off.
    Edge,
}

/// One thing the distributor is told, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// A 32-bit register of the distributor.
    Write(Write),
    /// `GICD_IROUTER<n>`: the core it goes to, by affinity.
    Route {
        /// From the distributor's base.
        offset: u64,
        /// The affinity.
        value: u64,
    },
    /// Wait until `GICD_CTLR.RWP` is clear, within the bound unbinding
    /// has; past it the machine stops, for the next owner's safety rests
    /// on the line being off (§3).
    Settle,
}

/// The steps of one change, in order; the rest none.
pub type Steps = [Option<Step>; 6];

/// Where a line stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Not enabled, and no core's.
    Off,
    /// Enabled, to the core and vector of its handler.
    On,
    /// Arrived and left active until `Ack`: enabled, and given to
    /// nobody meanwhile.
    Held,
}

/// What ends an interrupt a core took, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// `ICC_EOIR1_EL1`: its priority dropped; others may come.
    Drop,
    /// `ICC_DIR_EL1`: no longer active, so it may come again.
    Deactivate,
}

/// The steps of an arrival of a line, as the kernel makes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrival {
    /// `ICC_IAR1_EL1` read: active at this core.
    Take,
    /// The kernel switches it off, which [`Lines::off`] makes held.
    Off,
    /// Its end told, as [`Lines::end`] says then.
    End,
}

/// The order of an arrival (L-5): held before the end is told. A
/// plant (`plant-end-first`) tells the end first.
pub const ARRIVAL: [Arrival; 3] = if cfg!(feature = "plant-end-first") {
    [Arrival::Take, Arrival::End, Arrival::Off]
} else {
    [Arrival::Take, Arrival::Off, Arrival::End]
};

/// Why the table refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// No shared interrupt has that number.
    NotShared,
    /// The description gave it already (L-2 leaves a shared one out
    /// before it comes here).
    Given,
    /// The description never gave it.
    NotGiven,
    /// An arrival's off ([`Lines::off`] with `taking`) for a line that
    /// is not on: held already, or off. The kernel signals a line once
    /// for each `Ack`, so this is its memory gone wrong, never an
    /// unbinding (review C-LN-8).
    NotOn,
}

/// What an interrupt that a core took is, by [`Lines::took`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Take {
    /// No line given: the kernel's own, or nothing it asked for.
    NotLine,
    /// The line's last handler is this core's, at this vector.
    Vector(u8),
    /// Late (review C-LN-11): the line's last handler is another
    /// core's (its core and vector), or it never had one. It was
    /// forwarded here before an unbinding switched it off and taken
    /// after the unbinding's record retired, and may be bound again
    /// elsewhere. Nothing is owed for it: it is ended whole
    /// ([`gic::WHOLE`](super::gic::WHOLE)) at once and delivered to
    /// nobody. The deactivation is not to be left out: while it is
    /// active here, the line's next owner cannot take it, and a level
    /// that is still up comes to that owner only once this core has
    /// deactivated it.
    Late(Option<(u8, u8)>),
}

/// One shared interrupt's place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Slot {
    kind: Option<Kind>,
    state: State,
    /// Whether a handler was ever made for it: then `core` and
    /// `vector` are the last one's, until the next is.
    bound: bool,
    core: u8,
    vector: u8,
}

const EMPTY: Slot = Slot {
    kind: None,
    state: State::Off,
    bound: false,
    core: 0,
    vector: 0,
};

/// The machine's lines: which way each raises its interrupt, where it
/// stands, and the way back from its number to the core and vector of
/// its handler (L-6).
#[derive(Clone, Debug)]
pub struct Lines {
    slots: [Slot; SPIS],
}

impl Default for Lines {
    fn default() -> Self {
        Self::new()
    }
}

/// The bit of interrupt `number` in the 32-bit registers from `base`.
fn bit(base: u64, number: u32) -> Write {
    let word = u64::from(number.div_euclid(32)).saturating_mul(4);
    Write {
        offset: base.saturating_add(word),
        value: 1u32.checked_shl(number.rem_euclid(32)).unwrap_or(0),
    }
}

/// `GICD_IROUTER<number>` to the core whose `MPIDR_EL1` is `mpidr`.
fn route(number: u32, mpidr: u64) -> Step {
    Step::Route {
        offset: GICD_IROUTER.saturating_add(u64::from(number).saturating_mul(8)),
        value: mpidr & 0xff_00ff_ffff,
    }
}

/// Off by the enable bit, settled, and not active: what unbinding does,
/// and what switching on begins with.
fn quieted(number: u32) -> [Step; 3] {
    [
        Step::Write(bit(GICD_ICENABLER, number)),
        Step::Settle,
        Step::Write(bit(GICD_ICACTIVER, number)),
    ]
}

impl Lines {
    /// No line given.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            slots: [EMPTY; SPIS],
        }
    }

    fn slot(&self, number: u32) -> Result<&Slot, Refused> {
        let n = number.checked_sub(FIRST_SHARED).ok_or(Refused::NotShared)?;
        let n = usize::try_from(n).map_err(|_| Refused::NotShared)?;
        self.slots.get(n).ok_or(Refused::NotShared)
    }

    fn slot_mut(&mut self, number: u32) -> Result<&mut Slot, Refused> {
        let n = number.checked_sub(FIRST_SHARED).ok_or(Refused::NotShared)?;
        let n = usize::try_from(n).map_err(|_| Refused::NotShared)?;
        self.slots.get_mut(n).ok_or(Refused::NotShared)
    }

    /// The description gives line `number`, raised as `kind`. Once, at
    /// boot.
    ///
    /// # Errors
    /// [`Refused::NotShared`], [`Refused::Given`].
    pub fn give(&mut self, number: u32, kind: Kind) -> Result<(), Refused> {
        let slot = self.slot_mut(number)?;
        if slot.kind.is_some() {
            return Err(Refused::Given);
        }
        slot.kind = Some(kind);
        Ok(())
    }

    /// Where line `number` stands; none for one never given.
    #[must_use]
    pub fn state(&self, number: u32) -> Option<State> {
        let slot = self.slot(number).ok()?;
        slot.kind.map(|_| slot.state)
    }

    /// The boot's settings of the lines given, after every shared
    /// interrupt was switched off, settled, and cleared of what was
    /// pending and active (`gic::distributor`, C-LN-2): `GICD_ICFGR`
    /// for each word that has an edge in it, with the edges' bits.
    pub fn config(&self) -> impl Iterator<Item = Write> + '_ {
        (0..SPIS.div_ceil(16)).filter_map(move |w| {
            let value = (0..16).fold(0u32, |value, i| {
                let n = w.saturating_mul(16).saturating_add(i);
                let edge = self.slots.get(n).and_then(|s| s.kind) == Some(Kind::Edge);
                let shift = u32::try_from(i)
                    .unwrap_or(0)
                    .saturating_mul(2)
                    .saturating_add(1);
                value | u32::from(edge).checked_shl(shift).unwrap_or(0)
            });
            let first = u32::try_from(w)
                .ok()?
                .saturating_mul(16)
                .saturating_add(FIRST_SHARED);
            let word = u64::from(first.div_euclid(16)).saturating_mul(4);
            (value != 0).then_some(Write {
                offset: GICD_ICFGR.saturating_add(word),
                value,
            })
        })
    }

    /// Switch line `number` on for a handler on `core`, at `vector`,
    /// whose `MPIDR_EL1` is `mpidr`; or, held, on again (`Ack`).
    ///
    /// For a new handler (§3): off, settled, not active, and for an
    /// edge not pending, so that an edge of the earlier owner's time is
    /// not told to this one; then routed, then on. A level that is up
    /// comes, as it must: it is the device's state now. Held, it is
    /// deactivated at the distributor, from any core: a level still up
    /// comes again, and an edge that came while it was held arrives.
    /// On already, nothing.
    ///
    /// # Errors
    /// [`Refused::NotShared`], [`Refused::NotGiven`].
    pub fn on(
        &mut self,
        number: u32,
        (core, vector): (u8, u8),
        mpidr: u64,
    ) -> Result<Steps, Refused> {
        let slot = self.slot_mut(number)?;
        let kind = slot.kind.ok_or(Refused::NotGiven)?;
        let steps = match slot.state {
            State::On => [None; 6],
            State::Held => [
                (!cfg!(feature = "plant-ack-kept"))
                    .then_some(Step::Write(bit(GICD_ICACTIVER, number))),
                None,
                None,
                None,
                None,
                None,
            ],
            State::Off => {
                let [a, b, c] = quieted(number);
                let unpend = (kind == Kind::Edge && !cfg!(feature = "plant-edge-told"))
                    .then_some(Step::Write(bit(GICD_ICPENDR, number)));
                let tail = [
                    unpend,
                    Some(route(number, mpidr)),
                    Some(Step::Write(bit(GICD_ISENABLER, number))),
                ];
                let [d, e, f] = tail;
                slot.bound = true;
                slot.core = core;
                slot.vector = vector;
                [Some(a), Some(b), Some(c), d, e, f]
            }
        };
        slot.state = State::On;
        Ok(steps)
    }

    /// Switch line `number` off. `taking` if this core took its
    /// interrupt and has not told its end: then it is held, with nothing
    /// written, and [`Lines::end`] leaves it active. Otherwise (unbinding,
    /// from any core) by the enable bit, settled, and not active: a core
    /// that took it meanwhile finds that the vector names nobody.
    ///
    /// # Errors
    /// [`Refused::NotShared`], [`Refused::NotGiven`]; [`Refused::NotOn`]
    /// for `taking` and a line that is held or off, which is left as it
    /// is.
    pub fn off(&mut self, number: u32, taking: bool) -> Result<Steps, Refused> {
        let slot = self.slot_mut(number)?;
        slot.kind.ok_or(Refused::NotGiven)?;
        match (slot.state, taking) {
            (State::On, true) => {
                slot.state = State::Held;
                Ok([None; 6])
            }
            (State::Held | State::Off, true) => Err(Refused::NotOn),
            (State::Off, false) => Ok([None; 6]),
            (State::On | State::Held, false) => {
                slot.state = State::Off;
                let [a, b, c] = quieted(number);
                Ok([Some(a), Some(b), Some(c), None, None, None])
            }
        }
    }

    /// Whose interrupt `number` is: the core and vector of the last
    /// handler made for the line, whether it is still bound or not;
    /// none for anything else, which the kernel gave to nobody.
    ///
    /// A core that took the line before another unbound it (review
    /// C-LN-7) is told the vector it was taken for, which the kernel
    /// then finds names nobody (`Kernel::arrive`, `Arrived::Unbound`).
    /// It is never the next handler's: the kernel refuses a handler for
    /// a group while a record that unbound one of that group's is not
    /// retired (`Kernel::irq_kept`, `Busy`), a core answers that record
    /// only under the lock in the entry where it takes its interrupt,
    /// and its end is told in that same entry (`Enters::handled`). So
    /// no new handler is made between a take and its end.
    #[must_use]
    pub fn taken(&self, number: u32) -> Option<(u8, u8)> {
        let slot = self.slot(number).ok()?;
        (slot.kind.is_some() && slot.bound).then_some((slot.core, slot.vector))
    }

    /// What interrupt `number`, taken by `core`, is to it ([`Take`]).
    #[must_use]
    pub fn took(&self, number: u32, core: u8) -> Take {
        if self.state(number).is_none() {
            return Take::NotLine;
        }
        match self.taken(number) {
            Some((to, vector)) if to == core => Take::Vector(vector),
            whose => Take::Late(whose),
        }
    }

    /// What ends interrupt `number`, which this core took: the drop of
    /// its priority, then its deactivation; for a line, deactivation
    /// only while it is on. A held one stays active until `Ack`. One
    /// that is off was taken before an unbinding that deactivated it
    /// (`GICD_ICACTIVER`, after it was disabled and settled, so it was
    /// not taken again since): it is not deactivated a second time,
    /// since what `ICC_DIR_EL1` does to an interrupt that is not
    /// active is not cited here (review C-LN-9).
    #[must_use]
    pub fn end(&self, number: u32) -> [Option<End>; 2] {
        let slot = self.slot(number).ok().filter(|s| s.kind.is_some());
        let deactivate = slot.is_none_or(|s| s.state == State::On);
        [Some(End::Drop), deactivate.then_some(End::Deactivate)]
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::panic
)]
mod tests {
    use super::*;

    /// A distributor and one CPU interface with `EOImode = 1`, as the
    /// architecture says they behave, for one interrupt at a time.
    struct Gic {
        enabled: [u32; 32],
        pending: [u32; 32],
        active: [u32; 32],
        edge: [u32; 64],
        route: [Option<u64>; 1020],
        /// Each line's input from its device.
        up: [bool; 1020],
        /// Whether `RWP` was waited on since the last disable.
        settled: bool,
        /// How many times each was taken.
        times: [u32; 1020],
    }

    fn has(words: &[u32], n: u32) -> bool {
        words[(n / 32) as usize] & 1 << (n % 32) != 0
    }

    fn set(words: &mut [u32], n: u32, on: bool) {
        let w = &mut words[(n / 32) as usize];
        if on {
            *w |= 1 << (n % 32);
        } else {
            *w &= !(1 << (n % 32));
        }
    }

    impl Default for Gic {
        fn default() -> Self {
            Self {
                enabled: [0; 32],
                pending: [0; 32],
                active: [0; 32],
                edge: [0; 64],
                route: [None; 1020],
                up: [false; 1020],
                settled: false,
                times: [0; 1020],
            }
        }
    }

    impl Gic {
        fn is_edge(&self, n: u32) -> bool {
            self.edge[(n / 16) as usize] & 1 << ((n % 16) * 2 + 1) != 0
        }

        fn apply(&mut self, step: Step) {
            match step {
                Step::Settle => self.settled = true,
                Step::Route { offset, value } => {
                    self.route[((offset - GICD_IROUTER) / 8) as usize] = Some(value);
                }
                Step::Write(w) => {
                    let (base, word) = (w.offset & !0x7f, ((w.offset & 0x7f) / 4) as usize);
                    let bits = |words: &mut [u32], on: bool| {
                        for b in 0..32 {
                            if w.value & 1 << b != 0 {
                                set(words, word as u32 * 32 + b, on);
                            }
                        }
                    };
                    match base {
                        GICD_ISENABLER => bits(&mut self.enabled, true),
                        GICD_ICENABLER => {
                            bits(&mut self.enabled, false);
                            self.settled = false;
                        }
                        GICD_ICPENDR => bits(&mut self.pending, false),
                        GICD_ICACTIVER => bits(&mut self.active, false),
                        _ if (GICD_ICFGR..GICD_ICFGR + 0x100).contains(&w.offset) => {
                            self.edge[((w.offset - GICD_ICFGR) / 4) as usize] = w.value;
                        }
                        _ => panic!("no such register {:#x}", w.offset),
                    }
                }
            }
        }

        fn apply_all(&mut self, steps: Steps) {
            for step in steps.into_iter().flatten() {
                self.apply(step);
            }
        }

        /// The device raises line `n` (a level up, or one edge).
        fn raise(&mut self, n: u32) {
            if self.is_edge(n) {
                set(&mut self.pending, n, true);
            } else {
                self.up[n as usize] = true;
            }
        }

        /// The driver has seen to the device: a level goes down.
        fn lower(&mut self, n: u32) {
            self.up[n as usize] = false;
        }

        /// What the core would take now, if anything.
        fn signalled(&self, n: u32) -> bool {
            let pending = has(&self.pending, n) || !self.is_edge(n) && self.up[n as usize];
            has(&self.enabled, n) && pending && !has(&self.active, n)
        }

        fn take(&mut self, n: u32) -> bool {
            if !self.signalled(n) {
                return false;
            }
            set(&mut self.active, n, true);
            set(&mut self.pending, n, false);
            self.times[n as usize] += 1;
            true
        }

        fn end(&mut self, n: u32, ends: [Option<End>; 2]) {
            for end in ends.into_iter().flatten() {
                if end == End::Deactivate {
                    // What DIR does to one that is not active is not
                    // cited (C-LN-9): never asked of the model.
                    assert!(has(&self.active, n), "DIR of {n}, which is not active");
                    set(&mut self.active, n, false);
                }
            }
        }

        /// An arrival in `order`: true if it was taken.
        fn arrive(&mut self, lines: &mut Lines, n: u32, order: [Arrival; 3]) -> bool {
            let mut took = false;
            for step in order {
                match step {
                    Arrival::Take => took = self.take(n),
                    Arrival::Off if took => self.apply_all(lines.off(n, true).unwrap()),
                    Arrival::End if took => self.end(n, lines.end(n)),
                    _ => {}
                }
            }
            took
        }
    }

    const LEVEL: u32 = 40;
    const EDGE: u32 = 77;
    const CORE: u64 = 0x8000_0002;

    fn machine() -> (Gic, Lines) {
        let mut lines = Lines::new();
        lines.give(LEVEL, Kind::Level).unwrap();
        lines.give(EDGE, Kind::Edge).unwrap();
        let mut gic = Gic::default();
        for w in lines.config() {
            gic.apply(Step::Write(w));
        }
        (gic, lines)
    }

    #[test]
    fn the_description_gives_each_line_once_and_only_shared_ones() {
        let mut lines = Lines::new();
        assert_eq!(lines.give(31, Kind::Level), Err(Refused::NotShared));
        assert_eq!(lines.give(SHARED_END, Kind::Level), Err(Refused::NotShared));
        assert_eq!(lines.give(32, Kind::Edge), Ok(()));
        assert_eq!(lines.give(1019, Kind::Level), Ok(()));
        assert_eq!(lines.give(32, Kind::Level), Err(Refused::Given));
        assert_eq!(lines.on(33, (0, 0), 0), Err(Refused::NotGiven));
        assert_eq!(lines.off(33, false), Err(Refused::NotGiven));
        assert_eq!(lines.state(33), None);
        assert_eq!(lines.state(32), Some(State::Off));
        // The edge's bit in its word: 32 is the first of GICD_ICFGR2.
        let mut config = lines.config();
        assert_eq!(
            config.next(),
            Some(Write {
                offset: GICD_ICFGR + 8,
                value: 0b10
            })
        );
        assert_eq!(config.next(), None);
    }

    #[test]
    fn switched_on_it_is_off_settled_inactive_unpended_routed_then_on() {
        let (_, mut lines) = machine();
        let steps = lines.on(EDGE, (2, 7), CORE).unwrap();
        let w = |base| Some(Step::Write(bit(base, EDGE)));
        assert_eq!(
            steps,
            [
                w(GICD_ICENABLER),
                Some(Step::Settle),
                w(GICD_ICACTIVER),
                w(GICD_ICPENDR),
                Some(Step::Route {
                    offset: GICD_IROUTER + u64::from(EDGE) * 8,
                    value: 2,
                }),
                w(GICD_ISENABLER),
            ]
        );
        assert_eq!(
            bit(GICD_ISENABLER, EDGE),
            Write {
                offset: 0x0108,
                value: 1 << 13
            }
        );
        assert_eq!(lines.taken(EDGE), Some((2, 7)));
        // A level is not unpended: what it says is the device's now.
        let steps = lines.on(LEVEL, (0, 3), 0).unwrap();
        assert!(!steps.contains(&Some(Step::Write(bit(GICD_ICPENDR, LEVEL)))));
        assert_eq!(lines.on(LEVEL, (0, 3), 0).unwrap(), [None; 6], "on already");
    }

    #[test]
    fn a_level_comes_once_for_each_ack_and_once_more() {
        let (mut gic, mut lines) = machine();
        gic.apply_all(lines.on(LEVEL, (0, 3), CORE).unwrap());
        gic.raise(LEVEL);
        let mut signals = 0;
        for acks in 0..5 {
            // However often the core looks, it takes it once.
            for _ in 0..4 {
                signals += u32::from(gic.arrive(&mut lines, LEVEL, ARRIVAL));
            }
            assert_eq!(signals, acks + 1);
            assert_eq!(lines.state(LEVEL), Some(State::Held));
            // Ack from any core: on again, and the level, still up, comes.
            gic.apply_all(lines.on(LEVEL, (0, 3), CORE).unwrap());
        }
        // The driver saw to it: nothing more comes.
        gic.lower(LEVEL);
        assert!(!gic.arrive(&mut lines, LEVEL, ARRIVAL));
        assert_eq!(signals, 5);
    }

    #[test]
    fn the_end_told_before_the_line_is_held_lets_a_level_in_again() {
        // The plant's order: the end first deactivates it, and the
        // level, still up, is taken again before any Ack.
        let wrong = [Arrival::Take, Arrival::End, Arrival::Off];
        let caught = |order: [Arrival; 3]| {
            let (mut gic, mut lines) = machine();
            gic.apply_all(lines.on(LEVEL, (0, 3), CORE).unwrap());
            gic.raise(LEVEL);
            assert!(gic.arrive(&mut lines, LEVEL, order));
            gic.take(LEVEL)
        };
        assert!(!caught(ARRIVAL), "held before the end: not again");
        assert!(caught(wrong), "the end before the off: the level again");
        assert_eq!(ARRIVAL, [Arrival::Take, Arrival::Off, Arrival::End]);
    }

    #[test]
    fn an_edge_of_the_earlier_owner_is_not_told_to_the_next() {
        let (mut gic, mut lines) = machine();
        gic.apply_all(lines.on(EDGE, (0, 3), CORE).unwrap());
        gic.raise(EDGE);
        assert!(gic.arrive(&mut lines, EDGE, ARRIVAL));
        // One edge while held is remembered, and comes after Ack.
        gic.raise(EDGE);
        gic.raise(EDGE);
        assert!(!gic.take(EDGE));
        gic.apply_all(lines.on(EDGE, (0, 3), CORE).unwrap());
        assert!(gic.arrive(&mut lines, EDGE, ARRIVAL));
        // Unbound while held, from another core; the device sends again
        // while nobody has it; the next handler is made.
        gic.apply_all(lines.off(EDGE, false).unwrap());
        assert!(gic.settled, "off holds once RWP says so");
        assert_eq!(
            lines.taken(EDGE),
            Some((0, 3)),
            "the last handler's, which is unbound"
        );
        gic.raise(EDGE);
        gic.apply_all(lines.on(EDGE, (1, 4), CORE).unwrap());
        let told = gic.take(EDGE);
        assert!(!told, "the earlier owner's edge is not the new one's");
        // One that comes now is told, rightly.
        gic.raise(EDGE);
        assert!(gic.arrive(&mut lines, EDGE, ARRIVAL));
        assert_eq!(gic.route[EDGE as usize], Some(CORE & 0xff_00ff_ffff));
    }

    #[test]
    fn unbinding_holds_off_and_a_core_that_took_it_ends_it_whole() {
        let (mut gic, mut lines) = machine();
        gic.apply_all(lines.on(LEVEL, (0, 3), CORE).unwrap());
        gic.raise(LEVEL);
        // Taken on its core; unbound from another before the kernel
        // there saw it: the unbinding deactivated it, and the vector
        // the core is told names nobody (§4); its end drops the
        // priority and deactivates nothing.
        assert!(gic.take(LEVEL));
        gic.apply_all(lines.off(LEVEL, false).unwrap());
        assert_eq!(
            lines.taken(LEVEL),
            Some((0, 3)),
            "the vector it was taken for"
        );
        assert_eq!(lines.end(LEVEL), [Some(End::Drop), None]);
        gic.end(LEVEL, lines.end(LEVEL));
        assert!(!has(&gic.active, LEVEL) && !has(&gic.enabled, LEVEL));
        assert!(!gic.take(LEVEL), "off: the level is up and nobody gets it");
        // The next handler gets it at once: the device's state now.
        gic.apply_all(lines.on(LEVEL, (1, 5), CORE).unwrap());
        assert!(gic.arrive(&mut lines, LEVEL, ARRIVAL));
        assert_eq!(lines.taken(LEVEL), Some((1, 5)));
        // Unbound while held: off, and not active.
        gic.apply_all(lines.off(LEVEL, false).unwrap());
        assert!(!has(&gic.active, LEVEL) && !has(&gic.enabled, LEVEL));
        assert_eq!(lines.off(LEVEL, false).unwrap(), [None; 6], "off already");
    }

    #[test]
    fn a_take_from_before_an_unbinding_ends_before_the_next_handler() {
        // C-LN-7: core A takes the line (IAR) and waits for the lock;
        // core B unbinds it. A new handler for the group is Busy in the
        // kernel until A has answered B's record, which A does under
        // the lock in the same entry that tells its end: so the stale
        // end comes before the rebind, and the next owner's take is its
        // own.
        let (mut gic, mut lines) = machine();
        gic.apply_all(lines.on(LEVEL, (0, 3), CORE).unwrap());
        gic.raise(LEVEL);
        assert!(gic.take(LEVEL), "A's take");
        gic.apply_all(lines.off(LEVEL, false).unwrap());
        assert_eq!(lines.taken(LEVEL), Some((0, 3)), "A is told its old vector");
        gic.end(LEVEL, lines.end(LEVEL));
        assert!(!gic.take(LEVEL));
        gic.apply_all(lines.on(LEVEL, (2, 9), CORE).unwrap());
        assert!(gic.arrive(&mut lines, LEVEL, ARRIVAL), "C's take, its own");
        assert_eq!(lines.taken(LEVEL), Some((2, 9)));
        assert_eq!(lines.state(LEVEL), Some(State::Held));
        assert_eq!(gic.times[LEVEL as usize], 2);
        // An edge the same way: unbound while A holds its take.
        gic.apply_all(lines.on(EDGE, (0, 4), CORE).unwrap());
        gic.raise(EDGE);
        assert!(gic.take(EDGE));
        gic.apply_all(lines.off(EDGE, false).unwrap());
        gic.end(EDGE, lines.end(EDGE));
        gic.apply_all(lines.on(EDGE, (1, 4), CORE).unwrap());
        assert!(!gic.take(EDGE), "nothing of A's for the next owner");
    }

    #[test]
    fn an_arrival_off_for_a_line_that_is_not_on_is_refused_loudly() {
        // C-LN-8: never a silent unbinding.
        let (mut gic, mut lines) = machine();
        assert_eq!(lines.off(LEVEL, true), Err(Refused::NotOn), "off");
        gic.apply_all(lines.on(LEVEL, (0, 3), CORE).unwrap());
        gic.raise(LEVEL);
        assert!(gic.arrive(&mut lines, LEVEL, ARRIVAL));
        assert_eq!(lines.off(LEVEL, true), Err(Refused::NotOn), "held");
        assert_eq!(lines.state(LEVEL), Some(State::Held), "left as it is");
        assert!(has(&gic.enabled, LEVEL) && has(&gic.active, LEVEL));
    }

    #[test]
    fn everything_else_is_deactivated_at_its_end() {
        let lines = Lines::new();
        for number in [1, 27, 32, 500, 1019] {
            assert_eq!(lines.end(number), [Some(End::Drop), Some(End::Deactivate)]);
        }
        let (_, mut lines) = machine();
        lines.on(LEVEL, (0, 3), 0).unwrap();
        assert_eq!(
            lines.end(LEVEL),
            [Some(End::Drop), Some(End::Deactivate)],
            "on, not held"
        );
        lines.off(LEVEL, true).unwrap();
        assert_eq!(lines.end(LEVEL), [Some(End::Drop), None]);
        // A line that is off: whatever took it, its unbinding
        // deactivated it.
        assert_eq!(lines.end(EDGE), [Some(End::Drop), None]);
    }
    /// C-LN-11: a level forwarded to core A, then unbound (the record
    /// retired), then bound to core C; A's `IAR` returns it only now.
    /// A finds it late, ends it whole, and the level, still up, comes
    /// to C after that deactivation and not before.
    #[test]
    fn a_line_taken_late_after_it_was_bound_elsewhere_is_ended_whole() {
        let (mut gic, mut lines) = machine();
        let (a, c) = (1u8, 2u8);
        gic.apply_all(lines.on(LEVEL, (a, 5), CORE).unwrap());
        gic.raise(LEVEL);
        // Forwarded to A's CPU interface: A will read it, whatever the
        // distributor is told before that.
        assert!(gic.signalled(LEVEL));
        gic.apply_all(lines.off(LEVEL, false).unwrap());
        gic.apply_all(lines.on(LEVEL, (c, 9), CORE + 1).unwrap());
        // A's IAR, late: active at A.
        set(&mut gic.active, LEVEL, true);
        assert!(
            !gic.signalled(LEVEL),
            "C cannot have it while it is active at A"
        );
        assert_eq!(lines.took(LEVEL, a), Take::Late(Some((c, 9))));
        assert_eq!(lines.took(LEVEL, c), Take::Vector(9));
        assert_eq!(lines.end(LEVEL), crate::aarch64::gic::WHOLE);
        gic.end(LEVEL, crate::aarch64::gic::WHOLE);
        assert_eq!(
            lines.state(LEVEL),
            Some(State::On),
            "nothing of C's handler changed"
        );
        assert!(gic.take(LEVEL), "the level, still up, comes to C");
        // A drop alone would leave it active at A, and C would never
        // hear it.
        let (mut gic, mut lines) = machine();
        gic.apply_all(lines.on(LEVEL, (a, 5), CORE).unwrap());
        gic.raise(LEVEL);
        gic.apply_all(lines.off(LEVEL, false).unwrap());
        gic.apply_all(lines.on(LEVEL, (c, 9), CORE + 1).unwrap());
        set(&mut gic.active, LEVEL, true);
        gic.end(LEVEL, [Some(End::Drop), None]);
        assert!(!gic.take(LEVEL));
        // Never a line: not late.
        assert_eq!(lines.took(LEVEL + 1, a), Take::NotLine);
        // A line never bound: late, with no handler.
        let (_, lines) = machine();
        assert_eq!(lines.took(EDGE, a), Take::Late(None));
    }
}
