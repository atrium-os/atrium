//! Cells that do as they like (`columen-free`), on every core, for as
//! long as this is built for: they are answered, stopped, moved,
//! started again and taken down at random moments while they run. Run
//! in place of the tour, on a kernel that sweeps its whole state as it
//! goes: what is asked is that no sweep finds a fault, that every cell
//! can be taken down whatever it did, and that nothing of it is left.

use crate::starting::Plan;
use crate::tour::{Noted, PROBE};
use crate::{Event, Root};
use columen_abi::{Rights, SlotAddr};
use columen_rt::arch::own::counter;
use columen_rt::cap::{Cap, Endpoint, Frame, Kernel, Notification, Sched, Untyped};
use columen_rt::ipc::{self, Message};
use columen_rt::log::Line;
use columen_rt::record::Given;
use columen_rt::{again, Error, Gate};
use columen_scheduler::levels;

/// How long it goes on, in milliseconds.
const MILLIS: Option<&str> = option_env!("COLUMEN_FREE_MILLIS");
/// What the first random number is made from.
const SEED: Option<&str> = option_env!("COLUMEN_FREE_SEED");
/// How many cells there are at a time.
const CELLS: u64 = 5;
/// The first one's number.
const FIRST: u64 = 10;
/// The cells' levels are below this, the root task's own is above.
const LEVELS: u64 = 5;
/// How often a cell is asked to end before that is a failure.
const TRIES: u32 = 100_000;

/// The slots a cell begins with, as `columen-free` has them.
mod has {
    /// Its own CNode.
    pub const ROOT: u32 = 2;
    /// Its thread.
    pub const THREAD: u32 = 3;
    /// Its time.
    pub const TIME: u32 = 4;
    /// Its address space.
    pub const SPACE: u32 = 5;
    /// Memory to make things from.
    pub const MEMORY: u32 = 6;
    /// The endpoint all of them have.
    pub const PEERS: u32 = 7;
    /// The notification all of them have.
    pub const BELL: u32 = 8;
    /// The frame all of them have.
    pub const SHARED: u32 = 9;
    /// Another cell's thread.
    pub const OTHER: u32 = 10;
    /// Its time.
    pub const OTHERS_TIME: u32 = 11;
    /// Time to begin a thread with.
    pub const SPARE_TIME: u32 = 12;
}

/// A number from text, or `or` if there is none in it.
fn number(text: Option<&str>, or: u64) -> u64 {
    text.and_then(|t| t.parse().ok()).unwrap_or(or)
}

/// Random words, each from the last (xorshift).
struct Dice(u64);

impl Dice {
    fn word(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, of: u64) -> u64 {
        (self.word() >> 16).checked_rem(of).unwrap_or(0)
    }

    /// A budget and a period, in nanoseconds: from most of a core to very
    /// little.
    fn time(&mut self) -> (u64, u64) {
        let period = 1u64 << (18u64.saturating_add(self.below(5)));
        let budget = period >> self.below(4);
        (budget, period)
    }

    fn core(&mut self) -> u32 {
        u32::try_from(self.below(64)).unwrap_or(0)
    }
}

/// What every cell gets a copy of, and the slots they are in.
struct Shared {
    peers: (u32, Cap<Endpoint>),
    bell: (u32, Cap<Notification>),
    frame: (u32, Cap<Frame>),
    /// Time that is linked to that of one cell after another, as its
    /// second. No cell has it.
    second: (u32, Cap<Sched>),
}

/// What was seen.
#[derive(Default)]
struct Seen {
    begun: u64,
    not_begun: u64,
    ended: u64,
    faults: u64,
    calls: u64,
    traps: u64,
    went: u64,
    methods: u64,
    /// Calls that a cell's second thread answered.
    served: u64,
    /// Traps of theirs by chance alone.
    raw: u64,
    /// Times a cell's random number was found at nought: written by
    /// another cell, which may write its registers.
    noughts: u64,
    /// Levels given, and pairs of times linked.
    ranked: u64,
    linked: u64,
    meddled: u64,
    tries: u64,
}

/// Run them, and say what was seen: a line `free` with a number for
/// each kind of thing, and `free-ended` if everything could be taken
/// back.
///
/// # Errors
/// What went wrong of what must not.
pub fn run<G: Gate>(root: &mut Root<'_, Noted<G>>) -> Result<(), Error> {
    let k = root.k;
    let clock = root.clock.ok_or(Error::BadAnswer(1))?;
    let nanos = number(MILLIS, 60_000).saturating_mul(1_000_000);
    let end = clock.after(counter(), nanos).ok_or(Error::BadAnswer(2))?;
    let mut dice = Dice(number(SEED, 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut one = || root.slots.take().ok_or(Error::NoSlot);
    let (peers, bell, frame, second) = (one()?, one()?, one()?, one()?);
    let shared = Shared {
        peers: (peers.0, root.memory.make_at(&k, peers.1, 0)?),
        bell: (bell.0, root.memory.make_at(&k, bell.1, 0)?),
        frame: (frame.0, root.memory.make_at(&k, frame.1, 12)?),
        second: (second.0, root.memory.make_at(&k, second.1, 0)?),
    };
    // Above every cell, or one that never waits keeps the core.
    root.own
        .thread
        .set_priority(&k, levels::ROOT, root.own.thread)?;
    let left = root.slots.free();
    let mut seen = Seen::default();
    for cell in 0..CELLS {
        begin(
            root,
            &shared,
            &mut dice,
            &mut seen,
            FIRST.saturating_add(cell),
        );
    }
    // A cell has to run at all for this to say anything.
    if seen.not_begun != 0 {
        return Err(Error::BadAnswer(3));
    }
    let none = Message::empty(1);
    let some = Message {
        label: 1,
        words: &[1, 2, 3, 4, 5, 6, 7],
        caps: &[],
    };
    let mut answer = None;
    while counter() < end {
        let until = counter().saturating_add(1 << (10u64.saturating_add(dice.below(14))));
        let event = root.next(answer, until);
        answer = None;
        let cell = FIRST.saturating_add(dice.below(CELLS));
        match event {
            Ok(Event::Called(m)) => {
                seen.calls = seen.calls.saturating_add(1);
                if m.label == 1 && m.words == 6 {
                    let [traps, went, methods, served, raw, noughts] = m.first;
                    seen.traps = seen.traps.saturating_add(traps);
                    seen.went = seen.went.saturating_add(went);
                    seen.methods |= methods;
                    seen.served = seen.served.saturating_add(served);
                    seen.raw = seen.raw.saturating_add(raw);
                    seen.noughts = seen.noughts.saturating_add(noughts);
                }
                answer = match dice.below(8) {
                    // Its caller finds that nobody answers.
                    0 => None,
                    1 | 2 => Some(&some),
                    _ => Some(&none),
                };
            }
            Ok(Event::Stopped(r) | Event::NotStopped(r, _)) => {
                seen.faults = seen.faults.saturating_add(1);
                if dice.below(4) != 0 {
                    again_from_new(root, &shared, &mut dice, &mut seen, r.badge)?;
                }
            }
            Ok(Event::Stranger(_)) => seen.faults = seen.faults.saturating_add(1),
            Err(_) => {}
        }
        match dice.below(128) {
            0 => again_from_new(root, &shared, &mut dice, &mut seen, cell)?,
            1..24 => meddle(root, &shared, &mut dice, &mut seen, cell),
            _ => {}
        }
    }
    for cell in 0..CELLS {
        take_down(root, &mut seen, FIRST.saturating_add(cell))?;
    }
    for index in [
        shared.peers.0,
        shared.bell.0,
        shared.frame.0,
        shared.second.0,
    ] {
        let own = root.own.root;
        again(TRIES, || own.delete(&k, index), || ipc::yield_now(&k))?;
    }
    for (name, n) in [
        ("begun", seen.begun),
        ("not-begun", seen.not_begun),
        ("ended", seen.ended),
        ("faults", seen.faults),
        ("calls", seen.calls),
        ("traps", seen.traps),
        ("went", seen.went),
        ("methods", u64::from(seen.methods.count_ones())),
        ("served", seen.served),
        ("raw", seen.raw),
        ("noughts", seen.noughts),
        ("ranked", seen.ranked),
        ("linked", seen.linked),
        ("meddled", seen.meddled),
        ("tries", seen.tries),
    ] {
        Line::new().text("free ").text(name).hex(n).say(k.gate);
    }
    let whole = root.slots.free() == left && root.unsettled == 0;
    Line::new()
        .text(if whole {
            "free-ended ok"
        } else {
            "free-ended FAILED"
        })
        .hex(u64::from(root.unsettled))
        .say(k.gate);
    Ok(())
}

/// Make one and let it run. It may fail: the cells have copies of
/// what it is given and do with them as they like.
fn begin<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    shared: &Shared,
    dice: &mut Dice,
    seen: &mut Seen,
    number: u64,
) {
    let time = dice.time();
    // The second says what a millisecond is there.
    let given = [
        (Given::Service, has::PEERS, dice.word()),
        (Given::Patience, has::PEERS, root.nanos(1_000_000)),
    ];
    let plan = Plan {
        number,
        image: &PROBE,
        memory_bits: 20,
        stack_bits: 14,
        slot_bits: 6,
        time: root.own_time(time),
        given: &given,
    };
    let other = FIRST.saturating_add(dice.below(CELLS));
    let (first_core, spare_core) = (root.core_after(dice.core()), root.core_after(dice.core()));
    let made = root.make_cell(number, plan.memory_bits, plan.slot_bits, |root, new| {
        let k = root.k;
        let to = new.cnode;
        let all = Rights::ALL;
        let own = to.slot();
        let place = |slot| SlotAddr::within(own.index(), slot).ok_or(Error::NoSlot);
        // First, while there is a block of its size.
        let _: Cap<Untyped> = new.memory.make_at(&k, place(has::MEMORY)?, 17)?;
        let spare: Cap<Sched> = new.memory.make(&k, &mut new.slots, 0)?;
        root.give_time_on(spare, root.pair((1 << 18, 1 << 20)), spare_core)?;
        to.copy_owner(&k, own, has::ROOT, all)?;
        to.copy(&k, new.thread.slot(), has::THREAD, all)?;
        to.copy(&k, new.space.cap().slot(), has::SPACE, all)?;
        to.copy(&k, spare.slot(), has::SPARE_TIME, all)?;
        to.copy(&k, shared.peers.1.slot(), has::PEERS, all)?;
        to.copy(&k, shared.bell.1.slot(), has::BELL, all)?;
        to.copy(&k, shared.frame.1.slot(), has::SHARED, all)?;
        // Of a cell that is there, and stopped or not.
        if let Some(cell) = root.cell(other) {
            let _ = to.copy(&k, cell.thread.slot(), has::OTHER, all);
            let _ = to.copy(&k, cell.sched.slot(), has::OTHERS_TIME, all);
        }
        root.fill(new, &plan)
    });
    match made {
        Ok(()) => {
            seen.begun = seen.begun.saturating_add(1);
            if let Some(cell) = root.cell(number).copied() {
                let k = root.k;
                let own = cell.cnode;
                let to = Cap::<columen_rt::cap::CNode>::at(SlotAddr::root(own));
                let _ = to.copy(&k, cell.sched.slot(), has::TIME, Rights::ALL);
                let _ = root.give_time_on(cell.sched, root.pair(time), first_core);
                ranks(root, dice, seen, cell.sched);
            }
        }
        Err(_) => seen.not_begun = seen.not_begun.saturating_add(1),
    }
}

/// Give the time a level and a most, both below the root task's own.
fn ranks<G: Gate>(root: &Root<'_, Noted<G>>, dice: &mut Dice, seen: &mut Seen, sched: Cap<Sched>) {
    let level = u8::try_from(dice.below(LEVELS)).unwrap_or(0);
    let most = u8::try_from(dice.below(LEVELS)).unwrap_or(0).max(level);
    if let Some(control) = root.control.as_ref() {
        let went = control.set_priority(&root.k, sched, (level, most));
        seen.ranked = seen.ranked.saturating_add(u64::from(went.is_ok()));
    }
}

/// Take a cell down, whatever it is doing.
fn take_down<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    seen: &mut Seen,
    number: u64,
) -> Result<(), Error> {
    if root.cell(number).is_none() {
        return Ok(());
    }
    let mut last = Error::NoSlot;
    for _ in 0..TRIES {
        seen.tries = seen.tries.saturating_add(1);
        match root.take_down(number) {
            Ok(_) => {
                seen.ended = seen.ended.saturating_add(1);
                return Ok(());
            }
            Err(e) => last = e,
        }
        ipc::yield_now(&root.k);
    }
    Err(last)
}

fn again_from_new<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    shared: &Shared,
    dice: &mut Dice,
    seen: &mut Seen,
    number: u64,
) -> Result<(), Error> {
    take_down(root, seen, number)?;
    begin(root, shared, dice, seen, number);
    Ok(())
}

/// Do something to a cell that runs.
fn meddle<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    shared: &Shared,
    dice: &mut Dice,
    seen: &mut Seen,
    number: u64,
) {
    let k: Kernel<'_, Noted<G>> = root.k;
    let Some(cell) = root.cell(number).copied() else {
        begin(root, shared, dice, seen, number);
        return;
    };
    seen.meddled = seen.meddled.saturating_add(1);
    match dice.below(22) {
        16..19 => ranks(root, dice, seen, cell.sched),
        // One second for all: it goes from the cell that had it.
        19..21 => {
            let core = root.core_after(dice.core());
            let second = shared.second.1;
            for sched in [cell.sched, second] {
                let _ = root.give_time_on(sched, root.pair(dice.time()), core);
            }
            if let Some(control) = root.control.as_ref() {
                for n in 0..CELLS {
                    if let Some(had) = root.cell(FIRST.saturating_add(n)) {
                        let _ = control.set_second(&k, had.sched, None);
                    }
                }
                let went = control.set_second(&k, cell.sched, Some(second));
                seen.linked = seen.linked.saturating_add(u64::from(went.is_ok()));
            }
        }
        21 => {
            if let Some(control) = root.control.as_ref() {
                let _ = control.set_second(&k, cell.sched, None);
            }
        }
        0 | 1 => {
            let _ = cell.thread.suspend(&k);
        }
        2..5 => {
            let _ = cell.thread.resume(&k);
        }
        5..9 => {
            let core = root.core_after(dice.core());
            let _ = root.give_time_on(cell.sched, root.pair(dice.time()), core);
        }
        9 => {
            let _ = cell.sched.unbind(&k);
        }
        10..13 => {
            let _ = cell.thread.bind_sched(&k, cell.sched);
            let _ = cell.thread.resume(&k);
        }
        13 => {
            // What all of them have goes from all of them, and one
            // gets it again.
            let (index, slot, to) = match dice.below(3) {
                0 => (shared.peers.0, shared.peers.1.slot(), has::PEERS),
                1 => (shared.bell.0, shared.bell.1.slot(), has::BELL),
                _ => (shared.frame.0, shared.frame.1.slot(), has::SHARED),
            };
            let own = root.own.root;
            let went = again(TRIES, || own.revoke(&k, index), || ipc::yield_now(&k));
            if went.is_ok() {
                for n in 0..CELLS {
                    if let Some(cell) = root.cell(FIRST.saturating_add(n)) {
                        let cnode = Cap::<columen_rt::cap::CNode>::at(SlotAddr::root(cell.cnode));
                        let _ = cnode.copy(&k, slot, to, Rights::ALL);
                    }
                }
            }
        }
        14 => {
            let _ = ipc::signal(&k, shared.bell.1);
        }
        _ => {
            // As a cell calls: on the root task's time, for a moment.
            let until = counter().saturating_add(root.nanos(1 << 18));
            let _ = ipc::call(&k, shared.peers.1, &Message::empty(3), until);
        }
    }
}
