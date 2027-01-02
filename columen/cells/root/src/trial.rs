//! The boot test of the supervisor (docs/spec/columen-supervisor.md §9):
//! it starts the cells of its trial plan (`columen_supervisor::trial`),
//! and one of those, the witness, says how it went.

use crate::loader::Loader;
use crate::scheduler::Scheduler;
use crate::supervisor::{Supervisor, ASKER, SUPERVISOR};
use crate::tour::{room, Noted, Said};
use crate::{Event, Root};
use columen_abi::{Error as Status, Rights, FOREVER};
use columen_log::calls::{Severity, EPOCH_AT, MAY_READ, MOST_TEXT};
use columen_log::client::{Bounds, Reads};
use columen_rt::arch::own::counter;
use columen_rt::badge::InstanceBadge;
use columen_rt::cap::{Cap, Endpoint, Kernel};
use columen_rt::ipc::{self, Message};
use columen_rt::log::Line;
use columen_rt::start::{Service, INSTRUCTION};
use columen_rt::{Error, Gate};
use columen_scheduler::client::Way;
use columen_scheduler::LAST_NUMBER;
use columen_supervisor::calls::{MANAGER, READY};
use columen_supervisor::client::{Manager, No, State};
use columen_supervisor::events::{Event as Happened, What, Wrong, EVENTS};
use columen_supervisor::fetch::NoFile;
use columen_supervisor::manage::{How, RATE};
use columen_supervisor::trial::{
    parted, ASKS, BLOCKS, BREAKS, BROKEN, CARRIES, CHANGES, DEVICE, DRIVES, HOLDS, HOPES, LACKS,
    LAST_WORDS, LINES, LOOK, LOOKS, LOUD, NEVER, PLACED, PRODUCT_OF, READS, ROLES, SPOILED, STARTS,
    STORED, STRAYS_TO, TIDIES, WIDE, WRITES,
};
use columen_supervisor::FIRST_NUMBER;
use columen_supervisor::{Failures, Ran, Why};

/// The log is the first of the trial's entries that serve.
const LOG: usize = 0;
/// And the witness the fourth.
const WITNESS: usize = 3;
/// The times there are once everything is settled: the supervisor's, that
/// of the one that asks, of the driver, of whoever uses the disk, and of
/// those who read files, change them and tidy up, of whoever brings programs
/// from the store and of the one it brought, and the reserves of the store, the witness, the
/// log, the files, their disk, the other disk and the device manager; and of
/// the disk with partitions, whoever reads its table, whoever has places
/// there, and the two volumes in others; and of the network card, and whoever
/// has that.
const TIMES: u64 = 23;
/// How many fewer there are on a machine without devices: the five drivers
/// have none, nor whoever uses a disk, which fails without one; but the two
/// have whose programs the store says are no good, as it says nothing.
const TIMES_OF_DEVICES: u64 = 5 + 1 - 2;

/// How many times there are to be.
const fn times(devices: bool) -> u64 {
    if devices {
        TIMES
    } else {
        TIMES - TIMES_OF_DEVICES
    }
}

/// How long all of them may take, in nanoseconds: some two times what it
/// takes on a slow machine, which is up to two and a half minutes.
const PATIENCE: u64 = 300_000_000_000;

/// What the witness knows of a cell: the number of the instance that
/// told it last, how often it was told, and four words.
pub(crate) type Told = [u64; 6];

/// What the witness says of each, and how many times there are with the
/// scheduler that were not there before.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Seen {
    told: [Told; ROLES],
    times: u64,
}

impl Seen {
    fn of(&self, role: u32) -> Told {
        let role = usize::try_from(role).unwrap_or(usize::MAX);
        self.told.get(role).copied().unwrap_or([0; 6])
    }

    /// Whether everything has come to where it stays, on a machine with
    /// devices or without.
    fn is_settled(&self, devices: bool) -> bool {
        let [_, _, _, _, last, _] = self.of(ASKS);
        let [_, hoped, ..] = self.of(HOPES);
        let [_, _, loud, ..] = self.of(LOUD);
        let [_, never, ..] = self.of(NEVER);
        let [_, wrote, ..] = self.of(WRITES);
        let ([_, drives, ..], [_, looked, ..]) = (self.of(DRIVES), self.of(LOOKS));
        let ([_, blocks, ..], [_, reads, ..]) = (self.of(BLOCKS), self.of(READS));
        let ([_, changes, ..], [_, tidies, ..]) = (self.of(CHANGES), self.of(TIDIES));
        let ([_, stored, ..], [_, placed, ..]) = (self.of(STORED), self.of(PLACED));
        let [_, carries, ..] = self.of(CARRIES);
        let on_devices = [
            carries, stored, placed, changes, tidies, drives, blocks, reads,
        ];
        last == BROKEN.saturating_add(1)
            && (!devices || on_devices.iter().all(|told| *told != 0))
            && looked != 0
            && hoped != 0
            && wrote != 0
            && tried(loud)
            && tried(never)
            && self.times == times(devices)
    }
}

/// Whether one that fails each time can be given up after so many starts:
/// not before the sixth. There is no most to ask for on a boot: only those
/// of the last minute count, so the slower the machine is, the more there
/// are (15 were seen). That it is given up is asked of the supervisor, and
/// its own tests hold it to the number.
fn tried(times: u64) -> bool {
    times >= STARTS
}

/// How long one part of the checks may take, in nanoseconds, before it is
/// at an end with what it has seen. It is only met by a fault: 180 seconds
/// were not enough on a machine that was three times slower than usual.
pub(crate) const AT_MOST: u64 = 600_000_000_000;

/// How often it is looked, a tenth of a second apart, whether something
/// has come again. In the software machine the devices' manager and a
/// driver after it take 9 to 15 seconds, and 30 to 42 on a day when the
/// machine below was that much slower for everything.
const LOOKS_AGAIN: u32 = 1200;

pub(crate) fn look<G: Gate>(k: &Kernel<'_, G>, way: Cap<Endpoint>, role: u32, until: u64) -> Told {
    let ask = Message {
        label: LOOK,
        words: &[u64::from(role)],
        caps: &[],
    };
    ipc::call(k, way, &ask, until).map_or([0; 6], |a| a.first)
}

/// Ask the witness until everything is settled, or for as long as it may
/// take: what it said last.
fn settled<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    (way, scheduler, free): (Cap<Endpoint>, &Scheduler, u64),
    (by, devices): (Manager, bool),
) -> Seen {
    let k = root.k;
    let (core, clock) = (root.own.core, root.clock);
    let after = |ns| {
        let at = clock.as_ref().and_then(|c| c.after(counter(), ns));
        at.unwrap_or(FOREVER)
    };
    let end = after(PATIENCE);
    // Those that fail each time are not to be started once more.
    let are_down = || {
        let until = after(10_000_000_000);
        // Of the last two it is the store that tells, which has to have a
        // disk; and one fails without that.
        let names = match devices {
            true => [&b"loud"[..], b"never", b"spoiled", b"absent"],
            false => [&b"loud"[..], b"never", b"blocks", b"blocks"],
        };
        names.iter().all(|name| {
            let n = entry_of(&k, by, name, until).unwrap_or(u64::MAX);
            let state = by.state(&k, n, until);
            state.is_ok_and(|s| s.how == How::Failed)
        })
    };
    loop {
        let mut seen = Seen {
            told: [[0; 6]; ROLES],
            times: 0,
        };
        let soon = after(1_000_000_000);
        for (role, told) in (0..).zip(&mut seen.told) {
            *told = look(&k, way, role, soon);
        }
        let state = scheduler.way.state(&k, core, soon);
        seen.times = state.map_or(0, |state| free.saturating_sub(state.more));
        let late = counter() >= end;
        if late {
            who_is_late(&k, by, after(10_000_000_000));
        }
        if late || seen.is_settled(devices) && are_down() {
            let line = Line::new().text("root trial times");
            line.hex(seen.times).say(k.gate);
            // If this is late, whether the supervisor had no time left, or
            // was held up by one call.
            let its = root.cell(SUPERVISOR).map(|cell| cell.sched.consumed(&k));
            let longest = by.state(&k, 0, after(10_000_000_000)).map(|s| s.longest);
            if let (Some(Ok(its)), Ok(longest)) = (its, longest) {
                let line = Line::new().text("root supervisor ran").hex(its.ran);
                line.text(" dry").hex(its.emptied).say(k.gate);
                // On its own: a line that is too long loses its end.
                let line = Line::new().text("root supervisor longest step");
                line.hex(longest).say(k.gate);
            }
            for (role, told) in (0u64..).zip(&seen.told) {
                // Two to a line: more would be cut off at its end.
                for (part, some) in (0u64..).zip(told.chunks(2)) {
                    let line = Line::new().text("root trial").hex(role).hex(part);
                    some.iter().fold(line, |line, n| line.hex(*n)).say(k.gate);
                }
            }
            return seen;
        }
        // Nobody has a reason to call the root task meanwhile. What it
        // hears is that something stopped.
        if let Ok(event) = root.pause(after(20_000_000)) {
            if let Event::Stopped(r) = event {
                let line = Line::new().text("root trial stopped").hex(r.badge);
                let line = line.hex(r.cause).hex(r.instruction).hex(r.address);
                line.say(k.gate);
            }
            return seen;
        }
    }
}

/// It did not settle: say how each entry is, and what went wrong with any.
pub(crate) fn who_is_late<G: Gate>(k: &Kernel<'_, G>, by: Manager, until: u64) {
    for n in 0..32 {
        if let Ok(s) = by.state(k, n, until) {
            let line = Line::new().text("root late").hex(n).hex(s.how.raw());
            line.hex(s.epoch).hex(s.failures_by_run_time).say(k.gate);
        }
    }
    let mut from = 0;
    for _ in 0..600u32 {
        let Ok(event) = by.event(k, from, until) else {
            break;
        };
        from = event.number.saturating_add(1);
        if matches!(
            event.what,
            What::Wrong(_) | What::Fault(..) | What::Runs(_) | What::CutOff(..) | What::Down(_)
        ) {
            let line = Line::new().text("root late event").hex(event.instance);
            let what = event.what.raw();
            what.iter().fold(line, |line, n| line.hex(*n)).say(k.gate);
        }
    }
}

/// How many times there can be more, once those that ended have rested:
/// what one had of its core is taken until its period is over, which is
/// a tenth of a second at most.
fn free<G: Gate>(root: &mut Root<'_, Noted<G>>, scheduler: &Scheduler) -> Option<u64> {
    // Nobody calls: it is a wait.
    let rested = root.within(200_000_000);
    let _ = root.pause(rested);
    let soon = root.within(1_000_000_000);
    let state = scheduler.way.state(&root.k, root.own.core, soon);
    state.ok().map(|state| state.more)
}

/// Make the supervisor fault, as it would by a mistake of its own, and
/// hear of it.
fn make_it_fault<G: Gate>(root: &mut Root<'_, Noted<G>>) -> Result<bool, Error> {
    let k = root.k;
    let gone = Error::Kernel(Status::PeerGone);
    let thread = root.cell(SUPERVISOR).ok_or(gone)?.thread;
    thread.suspend(&k)?;
    let mut image = thread.read_registers(&k)?;
    *image.get_mut(INSTRUCTION).ok_or(gone)? = 0x10;
    thread.write_registers(&k, &image)?;
    thread.resume(&k)?;
    let clock = root.clock.as_ref();
    let soon = clock.and_then(|c| c.after(counter(), 1_000_000_000));
    let heard = root.pause(soon.unwrap_or(FOREVER))?;
    Ok(matches!(heard, Event::Stopped(r) if r.badge == SUPERVISOR && r.instruction == 0x10))
}

/// What must be so once everything is settled, whichever supervisor
/// started it.
fn checks<G: Gate>(said: &mut Said<'_, G>, seen: &Seen, names: [&str; 12], new: bool) {
    let [served, broken, given_up, loud, ended, devices, disk, placed, files, changes, stored, frames] =
        names;
    let [_, _, fine, odd, last, _] = seen.of(ASKS);
    // It asks without a pause, and is served by each that comes: the
    // calls that stood in the queue are answered by the next.
    let good = fine > 100 && odd == 0 && last == BROKEN.saturating_add(1);
    said.check(served, good);
    // Whoever is being served when it stops is let go with an error, and
    // the third time it has no way there any more, while the one beside
    // it, which did nothing, is served by the next. It was not started
    // again when it was done.
    let [_, times_told, let_go, epoch, others, _] = seen.of(BREAKS);
    said.check(
        broken,
        (times_told, let_go, epoch, others) == (1, BROKEN, 1, 0),
    );
    // One that stops each time is started six times, and then who asks it
    // is told, and does not wait for ever.
    let [_, starts, ..] = seen.of(NEVER);
    let [_, hoped, answers, _, end, _] = seen.of(HOPES);
    said.check(
        given_up,
        tried(starts) && (hoped, answers, end) == (1, 0, 1),
    );
    let [_, _, starts, answered, ..] = seen.of(LOUD);
    said.check(loud, tried(starts) && answered == 0);
    // One got a second time and no third, and none is left of it.
    let [_, held, given, more, ..] = seen.of(HOLDS);
    said.check(
        ended,
        (held, given, more, seen.times) == (1, 1, 0, times(said.devices)),
    );
    if !said.devices {
        return said.left_out(&[devices, disk, placed, files, changes, stored, frames]);
    }
    // The driver read of its own device what that is, whoever is no driver
    // was told no, and the one whose device is not there never ran.
    let [_, looked, refused, ..] = seen.of(LOOKS);
    let [_, lacks, ..] = seen.of(LACKS);
    let good = has_device(seen.of(DRIVES)) && (looked, refused, lacks) == (1, 1, 0);
    said.check(devices, good);
    // Whoever has the disk found on it what the script put there, or what
    // it wrote itself when it was there before; and was refused the rest.
    let [_, told, epoch, _, wrong, was_new] = seen.of(BLOCKS);
    let is = (epoch, wrong, was_new) == (1, 0, u64::from(new));
    // What it shares with the driver was nought: each supervisor makes that
    // anew.
    let [_, shares, before, ..] = seen.of(WIDE);
    said.check(disk, told != 0 && is && shares != 0 && before == 0);
    // Whoever has places on the disk with partitions found its own, as the
    // script made them, though the first table is damaged; was refused what
    // is beside them; and knows a partition that is not there from one that
    // nobody has spoken of. On the two volumes there it has gone on with
    // what the script began.
    let [_, told, epoch, _, wrong, rounds] = seen.of(PLACED);
    let went_on = rounds > parted::ROUNDS;
    said.check(placed, told != 0 && (epoch, wrong) == (1, 0) && went_on);
    // Whoever reads files found all of them as the script made them, and
    // the one it spoiled to be damaged.
    let [_, told, rounds, _, wrong, _] = seen.of(READS);
    said.check(files, told != 0 && rounds != 0 && wrong == 0);
    // Whoever changes files found what it had made, and what nobody needs
    // was freed.
    let ([_, _, rounds, _, wrong, _], [_, _, tidy, _, odd, _]) =
        (seen.of(CHANGES), seen.of(TIDIES));
    said.check(changes, rounds != 0 && tidy != 0 && (wrong, odd) == (0, 0));
    // One runs whose program is in the store alone, and nobody ever does
    // whose program is not there as it was named.
    let ([_, told, epoch, ..], other) = (seen.of(STORED), seen.of(SPOILED));
    said.check(stored, (told, epoch) == (1, 1) && other == [0; 6]);
    // Whoever has the network had its frames back from the peer, each once
    // and whole, and the peer's own; and those that are too long came as
    // slots with nothing in them.
    let [_, told, epoch, _, wrong, own] = seen.of(CARRIES);
    let good = (epoch, wrong) == (1, 0) && own >> 32 != 0;
    said.check(frames, told != 0 && good);
}

/// Whether what the driver told is of its device: what it was told that
/// that is, what it read itself, and what the device computed for it.
fn has_device(told: Told) -> bool {
    let [_, ids, _] = DEVICE.raw();
    let [_, times, claimed, read, odd, value] = told;
    let product = (1..=u64::from(PRODUCT_OF)).fold(1, u64::saturating_mul);
    let computed = value & u64::from(u32::MAX) == product;
    times != 0 && (claimed, read, odd) == (ids, ids, 0) && computed
}

/// Which entry has this name.
pub(crate) fn entry_of<G: Gate>(
    k: &Kernel<'_, G>,
    by: Manager,
    name: &[u8],
    until: u64,
) -> Option<u64> {
    (0..64).find(|n| by.list(k, *n, until).is_ok_and(|e| e.name() == name))
}

/// Ask how an entry is, a few times a second, until it is so.
fn comes_to<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    (by, entry): (Manager, u64),
    so: impl Fn(&State) -> bool,
) -> Option<State> {
    let k = root.k;
    for _ in 0..LOOKS_AGAIN {
        let state = by.state(&k, entry, root.within(3_000_000_000));
        if let Some(state) = state.ok().filter(&so) {
            return Some(state);
        }
        let moment = root.within(100_000_000);
        let _ = root.pause(moment);
    }
    None
}

/// Whether so many failures are told of an entry that was started so many
/// times: all, or as many as are left when others of its [`EVENTS`] have
/// pushed them out.
fn all_told(starts: u64, told: u64) -> bool {
    let full = u64::try_from(EVENTS).is_ok_and(|most| starts >= most);
    told == starts || full && told < starts
}

/// Of so many starts of one that says each time what it had not to say
/// and is given up, how many of those words the supervisor still tells.
/// Each start is two events, that it runs and what it said, and the end is
/// one more; of more than [`EVENTS`] the oldest are gone.
fn still_told(starts: u64) -> u64 {
    let all = starts.saturating_mul(2).saturating_add(1);
    let gone = all.saturating_sub(u64::try_from(EVENTS).unwrap_or(0));
    starts.saturating_sub(gone / 2)
}

/// What the supervisor says that happened to the store and the loud one.
#[derive(Default, PartialEq, Eq)]
struct Happens {
    /// The store stopped at a call of the one that makes it.
    stopped: u64,
    /// That one was cut off from it.
    cut: u64,
    /// The loud one said what it had not to say.
    spoke: u64,
    /// It was given up.
    given_up: u64,
    /// All else but that they were ready.
    odd: u64,
}

/// What is told of an entry that fails each time, held against the rule by
/// which it is started again ([`Failures`]).
#[derive(Clone, Copy)]
struct Rules {
    ran: Ran,
    failures: Failures,
    /// By the rule it is not to be started any more.
    given_up: bool,
    /// It was, or it was given up before.
    odd: bool,
}

impl Rules {
    const NEW: Rules = Rules {
        ran: Ran::NEVER,
        failures: Failures::NONE,
        given_up: false,
        odd: false,
    };

    fn add(&mut self, event: &Happened, hz: u64) {
        match event.what {
            What::Fault(..) | What::Wrong(_) => {
                self.odd |= self.given_up;
                self.ran.ends(event.at);
                let ran = self.ran.until(event.at);
                self.given_up = self.failures.one_more(ran, hz).is_none();
            }
            What::Runs(_) => {
                self.odd |= self.given_up;
                self.ran.starts(event.at);
            }
            What::Down(_) => self.odd |= !self.given_up,
            _ => {}
        }
    }
}

impl Happens {
    fn add(&mut self, event: &Happened, (store, loud): (bool, bool), breaks: u64) {
        let count = match event.what {
            What::Runs(_) => return,
            What::Fault(at, caller) if store && at != 0 && caller == breaks => &mut self.stopped,
            // Before the third time it is not cut off.
            What::CutOff(..) if event.instance == breaks && self.stopped == BROKEN => &mut self.cut,
            What::Wrong(Wrong::Said(READY)) if loud => &mut self.spoke,
            What::Down(Why::Failed) if loud && tried(self.spoke) => &mut self.given_up,
            _ if store || loud => &mut self.odd,
            _ => return,
        };
        *count = count.saturating_add(1);
    }
}

/// What whoever may manage asks for (note §6).
fn manages<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    said: &mut Said<'_, Noted<G>>,
    (it, witness): (&Supervisor, Cap<Endpoint>),
    seen: &Seen,
) -> Result<(), Error> {
    let k = root.k;
    let (index, at) = root.slots.take().ok_or(Error::NoSlot)?;
    let from = it.endpoint.slot();
    root.own
        .root
        .mint(&k, from, index, Rights::WRITE, MANAGER)?;
    let by = Manager(Cap::at(at));
    let until = root.within(20_000_000_000);

    let asks = entry_of(&k, by, b"asks", until);
    let never = entry_of(&k, by, b"never", until);
    let (asks, never) = (asks.unwrap_or(u64::MAX), never.unwrap_or(u64::MAX));
    let all = by.list(&k, 0, until).map(|e| e.entries);
    let behind = by.list(&k, it.entries, until);
    let [number, ..] = seen.of(ASKS);
    let ([_, starts, ..], [_, _, spoke, ..]) = (seen.of(NEVER), seen.of(LOUD));
    let runs = by.state(&k, asks, until);
    let failed = by.state(&k, never, until);
    said.check(
        "a-manager-is-told-what-there-is",
        (all, behind) == (Ok(it.entries), Err(No::Refused))
            && runs.is_ok_and(|s| (s.how, s.epoch, s.number) == (How::Runs, 1, number))
            && failed.is_ok_and(|s| (s.how, s.epoch) == (How::Failed, starts)),
    );
    let [breaks, ..] = seen.of(BREAKS);
    let cut = by.cut_off(&k, 0, until);
    said.check(
        "a-manager-is-told-who-was-cut-off",
        cut.is_ok_and(|[client, _, ways, caller, whom, _]| {
            ways != 0 && [client, caller, whom] == [breaks; 3]
        }) && by.cut_off(&k, 1, until) == Err(No::Refused),
    );

    let (store, loud) = (
        entry_of(&k, by, b"store", until),
        entry_of(&k, by, b"loud", until),
    );
    let hz = root.clock.as_ref().and_then(|c| c.after(0, 1_000_000_000));
    let mut rules = [Rules::NEW; 2];
    let mut happened = Happens::default();
    let mut from = 0;
    // There are 16 at most of each.
    for _ in 0..200u32 {
        let Ok(event) = by.event(&k, from, until) else {
            break;
        };
        from = event.number.saturating_add(1);
        let line = Line::new().text("root event").hex(event.number);
        let line = line.hex(event.at).hex(event.instance);
        let what = event.what.raw();
        what.iter().fold(line, |line, n| line.hex(*n)).say(k.gate);
        let entry = InstanceBadge::from_raw(event.instance).entry();
        let entry = u64::try_from(entry).ok();
        happened.add(&event, (entry == store, entry == loud), breaks);
        for (rules, whose) in rules.iter_mut().zip([loud, Some(never)]) {
            if entry == whose {
                rules.add(&event, hz.unwrap_or(0));
            }
        }
    }
    let all = Happens {
        stopped: BROKEN,
        cut: 1,
        spoke: still_told(spoke),
        given_up: 1,
        odd: 0,
    };
    // Each start of the two that fail was one that the supervisor's rule
    // allows, and there was none after the last.
    let kept = rules.iter().all(|rules| rules.given_up && !rules.odd);
    said.check("a-manager-is-told-what-happened", happened == all && kept);

    let stop = by.stop(&k, asks, until);
    let down = comes_to(root, (by, asks), |s| s.how == How::Stopped);
    // The witness hears no more of it.
    let told = look(&k, witness, ASKS, until);
    let _ = root.pause(root.within(300_000_000));
    let still = look(&k, witness, ASKS, until) == told && told != [0; 6];
    said.check(
        "who-is-stopped-stays-down",
        stop == Ok(()) && down.is_some_and(|s| s.number == number) && still,
    );
    let start = by.start(&k, asks, until);
    let up = comes_to(root, (by, asks), |s| s.how == How::Runs);
    let served = (0..50u32).any(|_| {
        let _ = root.pause(root.within(100_000_000));
        let [who, _, fine, ..] = look(&k, witness, ASKS, until);
        up.is_some_and(|s| s.number == who) && fine != 0
    });
    said.check(
        "who-is-started-runs-anew",
        start == Ok(0) && up.is_some_and(|s| s.epoch == 2 && s.number > number) && served,
    );

    // Between one request and the twentieth after it is a second at
    // least, however fast they are asked.
    let clock = root.clock;
    let from = counter();
    let late = root.within(30_000_000_000);
    let fine = (0..=u64::try_from(2 * RATE).unwrap_or(0))
        .filter(|_| by.state(&k, asks, late).is_ok())
        .count();
    let two = clock.as_ref().and_then(|c| c.after(from, 2_000_000_000));
    said.check(
        "who-asks-without-a-pause-waits",
        fine == 2 * RATE + 1 && two.is_some_and(|two| counter() >= two),
    );

    root.own.root.delete(&k, index)?;
    root.slots.give_back(index);
    Ok(())
}

/// The checks that need a device, in their order.
const OF_DEVICES: [&str; 12] = [
    "a-device-goes-to-the-next-driver",
    "drivers-start-again-with-who-manages",
    "a-device-is-no-other-entrys",
    "a-disk-goes-on-in-another-epoch",
    "places-are-said-to-each-driver",
    "what-two-share-outlives-both",
    "frames-go-on-in-another-epoch",
    "slots-outlast-who-gave-them",
    "frames-outlast-their-driver",
    "files-outlast-their-disks-driver",
    "files-outlast-the-store",
    "a-device-that-strays-is-told-of",
];

/// What becomes of a driver when it stops, and when whoever manages the
/// devices does (docs/spec/columen-devices.md §5).
fn devices<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    said: &mut Said<'_, Noted<G>>,
    (it, witness): (&Supervisor, Cap<Endpoint>),
) -> Result<(), Error> {
    let k = root.k;
    let (index, at) = root.slots.take().ok_or(Error::NoSlot)?;
    let own = root.own.root;
    own.mint(&k, it.endpoint.slot(), index, Rights::WRITE, MANAGER)?;
    let by = Manager(Cap::at(at));
    let until = root.within(AT_MOST);
    let entry = |name: &[u8]| entry_of(&k, by, name, until).unwrap_or(u64::MAX);
    let (drives, manages) = (entry(b"drives"), entry(b"devices"));
    let lacks = by.state(&k, entry(b"lacks"), until);
    said.check(
        "a-device-that-is-not-there-is-said",
        lacks.is_ok_and(|s| (s.how, s.failures_by_run_time) == (How::Absent, 0)),
    );
    if !said.devices {
        said.left_out(&OF_DEVICES);
        own.delete(&k, index)?;
        root.slots.give_back(index);
        return Ok(());
    }
    // Every driver writes a word into its device, and tells what was there
    // before: to each it is as it was to the first one.
    let [.., was] = look(&k, witness, DRIVES, until);
    let blocks = look(&k, witness, BLOCKS, until);
    // An instance of the driver later than that number has its device.
    let later = |root: &mut Root<'_, Noted<G>>, than: u64| {
        becomes(root, until, || {
            let told = look(&k, witness, DRIVES, until);
            let [who, ..] = told;
            let [.., is] = told;
            who > than && has_device(told) && is == was
        })
    };
    // The device was given back, or it could not be given to the next.
    let first = by.state(&k, drives, until).map_or(u64::MAX, |s| s.number);
    let ended = by.restart(&k, drives, until);
    let again = later(root, first);
    let same = by.state(&k, manages, until);
    said.check(
        "a-device-goes-to-the-next-driver",
        ended.is_ok() && again && same.is_ok_and(|s| s.epoch == 1),
    );
    // Whoever manages comes again: it finds the box whole, and the driver
    // is started again without a failure of its own.
    let second = by.state(&k, drives, until).map_or(u64::MAX, |s| s.number);
    let ended = by.restart(&k, manages, until);
    let again = later(root, second);
    let next = by.state(&k, manages, until);
    let driver = by.state(&k, drives, until);
    said.check(
        "drivers-start-again-with-who-manages",
        ended.is_ok()
            && again
            && next.is_ok_and(|s| (s.how, s.epoch, s.failures_by_run_time) == (How::Runs, 2, 0))
            && driver.is_ok_and(|s| (s.how, s.failures_by_run_time) == (How::Runs, 0)),
    );
    // To whoever manages after that one the device is nobody's, and still
    // no other entry has it: the supervisor knows whose it was.
    let third = driver.map_or(u64::MAX, |s| s.number);
    let mut good = by.stop(&k, drives, until) == Ok(());
    good &= by.restart(&k, manages, until).is_ok();
    good &= comes_to(root, (by, manages), |s| s.how == How::Runs).is_some();
    for name in [b"place-a", b"place-b"] {
        let other = entry(name);
        let before = by.state(&k, other, until).map_or(u64::MAX, |s| s.number);
        good &= by.start(&k, other, until).is_ok();
        let so = |s: &State| s.how == How::Absent && s.number > before;
        good &= comes_to(root, (by, other), so).is_some();
    }
    good &= by.start(&k, drives, until).is_ok() && later(root, third);
    said.check("a-device-is-no-other-entrys", good);
    // The disk's driver came again twice with whoever manages the devices.
    // Who uses the disk ran on, saw that it is another epoch, and found
    // what it had written.
    let [user, ..] = blocks;
    let goes_on = becomes(root, until, || {
        let [who, _, epoch, _, wrong, _] = look(&k, witness, BLOCKS, until);
        (who, epoch, wrong) == (user, 3, 0)
    });
    let disk = by.state(&k, entry(b"disk"), until);
    let disk = disk.is_ok_and(|s| (s.how, s.epoch, s.failures_by_run_time) == (How::Runs, 3, 0));
    said.check("a-disk-goes-on-in-another-epoch", goes_on && disk);
    // So did the other disk's, and whoever reads the table there said the
    // places once more.
    let placed = becomes(root, until, || {
        let [_, _, epoch, _, wrong, rounds] = look(&k, witness, PLACED, until);
        (epoch, wrong) == (3, 0) && rounds > parted::ROUNDS.saturating_add(3)
    });
    let parts = by.state(&k, entry(b"parts"), until);
    let parts = parts.is_ok_and(|s| (s.how, s.epoch, s.failures_by_run_time) == (How::Runs, 1, 0));
    said.check("places-are-said-to-each-driver", placed && parts);
    // Whoever uses it is another now, and the driver the same: what they
    // share is there as the last one left it, and is written and read again.
    let ended = by.restart(&k, entry(b"blocks"), until);
    let finds = becomes(root, until, || {
        let [who, _, epoch, _, wrong, new] = look(&k, witness, BLOCKS, until);
        let [other, _, before, ..] = look(&k, witness, WIDE, until);
        who > user && other == who && (epoch, wrong, new, before) == (3, 0, 0, 1)
    });
    let other = by.state(&k, entry(b"disk"), until);
    let stays = other.is_ok_and(|s| (s.how, s.epoch, s.failures_by_run_time) == (How::Runs, 3, 0));
    said.check(
        "what-two-share-outlives-both",
        ended.is_ok() && finds && stays,
    );
    frames(root, said, (by, witness), until);
    files(root, said, (by, witness), until);
    // What the supervisor says that it knows of both, to look at.
    for (n, state) in [(0u64, same), (1, next), (2, driver)] {
        let line = Line::new().text("root device state").hex(n);
        match state {
            Ok(s) => line.hex(s.epoch).hex(s.number).hex(s.failures_by_run_time),
            Err(_) => line.text("none"),
        }
        .say(k.gate);
    }
    let (mut strayed, mut odd) = (0u64, false);
    let mut from = 0;
    for _ in 0..600u32 {
        let Ok(event) = by.event(&k, from, until) else {
            break;
        };
        from = event.number.saturating_add(1);
        let entry = InstanceBadge::from_raw(event.instance).entry();
        if [Ok(drives), Ok(manages)].contains(&u64::try_from(entry)) {
            let line = Line::new().text("root device event").hex(event.at);
            let line = line.hex(event.instance);
            let what = event.what.raw();
            what.iter().fold(line, |line, n| line.hex(*n)).say(k.gate);
            if let What::Strayed(count, address) = event.what {
                let is = address >> 12 == STRAYS_TO >> 12 && Ok(drives) == u64::try_from(entry);
                strayed = strayed.saturating_add(1);
                odd |= !is || count == 0;
            }
        }
    }
    // Each of the two that were ended while somebody managed the devices
    // had its own write where it may not, and nobody had heard of it.
    said.check("a-device-that-strays-is-told-of", strayed >= 2 && !odd);
    own.delete(&k, index)?;
    root.slots.give_back(index);
    Ok(())
}

/// How the last of an entry's events are that say that its program could
/// not be had: how many, whether all of them are this one, and how often it
/// was said that it waits.
fn told_of<G: Gate>(
    k: &Kernel<'_, G>,
    by: Manager,
    entry: u64,
    file: NoFile,
    until: u64,
) -> (u64, bool, u64) {
    let (mut count, mut all, mut waits, mut from) = (0u64, true, 0u64, 0);
    // There are 16 at most of each.
    for _ in 0..600u32 {
        let Ok(event) = by.event(k, from, until) else {
            break;
        };
        from = event.number.saturating_add(1);
        let whose = InstanceBadge::from_raw(event.instance).entry();
        if u64::try_from(whose) != Ok(entry) {
            continue;
        }
        match event.what {
            What::Wrong(Wrong::File(not)) => {
                count = count.saturating_add(1);
                all &= not == file;
            }
            What::Wrong(_) | What::Fault(..) | What::Runs(_) => all = false,
            What::Waits => waits = waits.saturating_add(1),
            _ => {}
        }
    }
    (count, all, waits)
}

/// Programs that are in no image, but only their hashes
/// (docs/spec/columen-store-programs.md §8).
fn programs<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    said: &mut Said<'_, Noted<G>>,
    (it, witness): (&Supervisor, Cap<Endpoint>),
) -> Result<(), Error> {
    if !said.devices {
        // Nobody has a disk that the store could be on.
        said.left_out(&[
            "a-changed-file-never-runs",
            "a-file-that-is-not-there-is-said",
            "who-waits-for-its-program-is-seen",
            "a-program-comes-again-from-the-store",
        ]);
        return Ok(());
    }
    let k = root.k;
    let (index, at) = root.slots.take().ok_or(Error::NoSlot)?;
    let own = root.own.root;
    own.mint(&k, it.endpoint.slot(), index, Rights::WRITE, MANAGER)?;
    let by = Manager(Cap::at(at));
    let until = root.within(AT_MOST);
    let entry = |name: &[u8]| entry_of(&k, by, name, until).unwrap_or(u64::MAX);
    // One has a byte changed, and one is not there: each was tried as often
    // as any that fails, and nothing of either ever ran.
    for (name, file, check) in [
        (
            &b"spoiled"[..],
            NoFile::Changed,
            "a-changed-file-never-runs",
        ),
        (
            b"absent",
            NoFile::Absent,
            "a-file-that-is-not-there-is-said",
        ),
    ] {
        let entry = entry(name);
        let failed = comes_to(root, (by, entry), |s| s.how == How::Failed);
        let (count, all, _) = told_of(&k, by, entry, file, until);
        let line = Line::new().text("root program").hex(file.raw());
        line.hex(count).hex(all.into()).say(k.gate);
        said.check(
            check,
            failed.is_some_and(|s| all_told(s.epoch, count)) && tried(count) && all,
        );
    }
    // Whoever runs needs neither the store nor who brought it any more. When
    // it is started again it does, and waits as long as they are away.
    let (stored, fetch) = (entry(b"stored"), entry(b"fetch"));
    let first = look(&k, witness, STORED, until);
    let [who, ..] = first;
    let ended = (by.stop(&k, fetch, until), by.stop(&k, stored, until));
    let started = by.start(&k, stored, until);
    let waits = comes_to(root, (by, stored), |s| s.waits != 0 && s.how != How::Runs);
    let nobody = look(&k, witness, STORED, until) == first;
    let goes_on = by.start(&k, fetch, until);
    let runs = comes_to(root, (by, stored), |s| s.how == How::Runs);
    let tells = becomes(root, until, || {
        let [is, _, epoch, ..] = look(&k, witness, STORED, until);
        is > who && epoch == 2
    });
    said.check(
        "who-waits-for-its-program-is-seen",
        ended == (Ok(()), Ok(())) && started.is_ok() && waits.is_some() && nobody,
    );
    said.check(
        "a-program-comes-again-from-the-store",
        goes_on.is_ok()
            && tells
            && runs.is_some_and(|s| (s.epoch, s.failures_by_run_time) == (2, 0)),
    );
    own.delete(&k, index)?;
    root.slots.give_back(index);
    Ok(())
}

/// Look ten times a second until it is so, and not beyond that time.
pub(crate) fn becomes<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    until: u64,
    so: impl Fn() -> bool,
) -> bool {
    for _ in 0..LOOKS_AGAIN {
        if so() {
            return true;
        }
        if counter() >= until {
            return false;
        }
        let _ = root.pause(root.within(100_000_000));
    }
    false
}

/// Whoever has the network goes on with another driver, and the driver with
/// another of those (docs/spec/columen-network.md §7).
fn frames<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    said: &mut Said<'_, Noted<G>>,
    (by, witness): (Manager, Cap<Endpoint>),
    until: u64,
) {
    let k = root.k;
    let entry = |name: &[u8]| entry_of(&k, by, name, until).unwrap_or(u64::MAX);
    let (carries, network) = (entry(b"carries"), entry(b"network"));
    let first = by.state(&k, carries, until).map_or(u64::MAX, |s| s.number);
    // Its frames come and go, by this epoch of the driver, for an instance
    // later than that or the same.
    let goes_on = |root: &mut Root<'_, Noted<G>>, least: u64, epoch: u64| {
        let [_, before, ..] = look(&k, witness, CARRIES, until);
        becomes(root, until, || {
            let [who, told, is, _, wrong, _] = look(&k, witness, CARRIES, until);
            who >= least && is == epoch && wrong == 0 && told > before.saturating_add(1)
        })
    };
    let drives = |epoch| {
        let state = by.state(&k, network, until);
        state.is_ok_and(|s| (s.how, s.epoch, s.failures_by_run_time) == (How::Runs, epoch, 0))
    };
    // It came again twice with whoever manages the devices.
    let good = goes_on(root, first, 3) && drives(3);
    let same = by
        .state(&k, carries, until)
        .is_ok_and(|s| s.number == first);
    said.check("frames-go-on-in-another-epoch", good && same);
    // The driver has slots of the one that ends.
    let good = by.restart(&k, carries, until).is_ok()
        && goes_on(root, first.saturating_add(1), 3)
        && drives(3);
    said.check("slots-outlast-who-gave-them", good);
    let good = by.restart(&k, network, until) == Ok(0)
        && goes_on(root, first.saturating_add(1), 4)
        && drives(4);
    said.check("frames-outlast-their-driver", good);
}

/// Whoever reads files goes on when the driver of their disk is another one,
/// and when the store is (docs/spec/columen-store.md §9).
fn files<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    said: &mut Said<'_, Noted<G>>,
    (by, witness): (Manager, Cap<Endpoint>),
    until: u64,
) {
    let k = root.k;
    let entry = |name: &[u8]| entry_of(&k, by, name, until).unwrap_or(u64::MAX);
    let [reader, ..] = look(&k, witness, READS, until);
    let [changer, ..] = look(&k, witness, CHANGES, until);
    // It has read everything twice more: once, it may have been about to
    // end when this began. And two more changes were made.
    let goes_on = |root: &mut Root<'_, Noted<G>>| {
        [(READS, reader), (CHANGES, changer)]
            .iter()
            .all(|(role, whose)| {
                let [_, _, before, ..] = look(&k, witness, *role, until);
                becomes(root, until, || {
                    let [who, _, rounds, _, wrong, _] = look(&k, witness, *role, until);
                    who == *whose && wrong == 0 && rounds >= before.saturating_add(2)
                })
            })
    };
    for (name, epoch, check) in [
        // This one came again twice with whoever manages the devices.
        (&b"disk-of-files"[..], 4, "files-outlast-their-disks-driver"),
        (b"files", 2, "files-outlast-the-store"),
    ] {
        let it = entry(name);
        // Each only if what is before it was so: they can wait long.
        let good = goes_on(root)
            // Nobody runs who lost its way to it.
            && by.restart(&k, it, until) == Ok(0)
            && goes_on(root);
        let is = by.state(&k, it, until);
        let is =
            is.is_ok_and(|s| (s.how, s.epoch, s.failures_by_run_time) == (How::Runs, epoch, 0));
        said.check(check, good && is);
    }
    for role in [READS, CHANGES, TIDIES] {
        let line = Line::new().text("root files");
        let told = look(&k, witness, role, until);
        told.iter().fold(line, |line, n| line.hex(*n)).say(k.gate);
    }
    // For whoever looks at the disk afterwards: so many are to be there.
    let [_, _, rounds, ..] = look(&k, witness, CHANGES, until);
    Line::new().text("root changed").hex(rounds).say(k.gate);
}

/// The log, asked by whoever may read (docs/spec/columen-log.md §10).
struct Lines {
    by: Manager,
    log: Reads,
    until: u64,
}

impl Lines {
    /// A bit for each that uses a driver of a disk or of the network.
    fn behind_drivers(entry: &impl Fn(&[u8]) -> u64) -> u64 {
        let names = [
            &b"files"[..],
            b"placed",
            b"fat",
            b"exfat",
            b"parts",
            b"blocks",
            b"carries",
        ];
        let bit = |name: &&[u8]| {
            u32::try_from(entry(name))
                .ok()
                .and_then(|n| 1u64.checked_shl(n))
        };
        names.iter().filter_map(bit).fold(0, |all, one| all | one)
    }

    /// How many lines of an entry there are, all of them held against
    /// what they must be, and which.
    fn all<G: Gate>(
        &self,
        k: &Kernel<'_, G>,
        entry: u64,
        good: impl Fn(u64, &columen_log::rings::Line) -> bool,
    ) -> Option<(u64, Bounds)> {
        let bounds = self.log.bounds(k, entry, self.until).ok()?;
        let (mut from, mut count) = (0, 0u64);
        // A ring holds no more than 512.
        for _ in 0..600u32 {
            let Some((number, line)) = self.log.read(k, (entry, from), self.until).ok()? else {
                return Some((count, bounds));
            };
            let is = InstanceBadge::from_raw(line.who).entry();
            let theirs = u64::try_from(is).is_ok_and(|is| is == entry);
            if !theirs || !good(count, &line) {
                return None;
            }
            count = count.saturating_add(1);
            from = number.saturating_add(1);
        }
        None
    }

    /// The store of files names what is damaged, and once. On a machine
    /// that is slow it may also have waited in vain for the disk.
    fn damaged<G: Gate>(&self, k: &Kernel<'_, G>, said: &mut Said<'_, G>, files: u64) {
        let named = core::cell::Cell::new(0u64);
        let damaged = self.all(k, files, |_, line| {
            let text = line.text.iter().flat_map(|word| word.to_le_bytes());
            let length = usize::from(line.about.length);
            let text = text.take(length);
            let is_named = text.clone().eq(SPOILED_CHUNK.bytes());
            named.set(named.get().saturating_add(is_named.into()));
            line.about.severity == Severity::Error && (is_named || text.eq(UNSURE.bytes()))
        });
        said.check(
            "a-damaged-file-is-in-the-log",
            damaged.is_some_and(|(_, b)| (named.get(), b.lost) == (1, 0)),
        );
    }

    fn checks<G: Gate>(
        &self,
        root: &mut Root<'_, Noted<G>>,
        said: &mut Said<'_, Noted<G>>,
        seen: &Seen,
    ) {
        let k = root.k;
        let entry = |name: &[u8]| entry_of(&k, self.by, name, self.until).unwrap_or(u64::MAX);
        let (store, writes) = (entry(b"store"), entry(b"writes"));
        let (asks, log) = (entry(b"asks"), entry(b"log"));

        // Three instances of the store stopped, each at once after it had
        // said so.
        let last = self.all(&k, store, |n, line| {
            let text = line.text.iter().flat_map(|word| word.to_le_bytes());
            let length = usize::from(line.about.length);
            line.code == n.saturating_add(1)
                && line.about.severity == Severity::Error
                && line.about.lost == 0
                && text.take(length).eq(LAST_WORDS.bytes())
        });
        said.check(
            "last-words-are-kept",
            last.is_some_and(|(n, b)| n == BROKEN && (b.pushed, b.lost) == (0, 0)),
        );
        if said.devices {
            self.damaged(&k, said, entry(b"files"));
        } else {
            said.left_out(&["a-damaged-file-is-in-the-log"]);
        }
        // One said more than a ring holds: its last lines are there, and
        // how many are not is known.
        let [_, _, refused, ..] = seen.of(WRITES);
        let held = self.all(&k, writes, |_, line| {
            usize::from(line.about.length) == MOST_TEXT && line.text == [WS; MOST_TEXT / 8]
        });
        let newest = held.and_then(|(_, b)| {
            let from = b.next.saturating_sub(1);
            let line = self.log.read(&k, (writes, from), self.until);
            line.ok().flatten().map(|(_, line)| line.code)
        });
        said.check(
            "who-says-too-much-pushes-out-its-own",
            newest == LINES.checked_sub(1)
                && held.is_some_and(|(n, b)| {
                    n == 64
                        && n.saturating_add(b.pushed) == LINES
                        && b.next == (1 << EPOCH_AT) | LINES
                        && b.oldest == b.next.saturating_sub(n)
                        && b.lost == 0
                }),
        );
        said.check("who-says-may-not-read", refused == 1);

        // Another comes in its place. What it kept is gone, as is said by
        // the numbers, and who says lines goes on.
        let before = self.by.state(&k, log, self.until);
        let again = self.by.restart(&k, log, self.until);
        let next = comes_to(root, (self.by, log), |s| s.how == How::Runs && s.epoch == 2);
        let newer = before.is_ok_and(|b| next.is_some_and(|n| b.epoch == 1 && n.number > b.number));
        let mut goes_on = false;
        // Whoever was at it when it stopped is quiet for 25 seconds.
        for _ in 0..400u32 {
            let moment = root.within(100_000_000);
            let _ = root.pause(moment);
            let any = self.all(&k, asks, |_, _| true);
            goes_on = any.is_some_and(|(n, b)| n != 0 && b.oldest == 2 << EPOCH_AT);
            if goes_on {
                break;
            }
        }
        // Whoever had lost its way to a driver that is not there, which has
        // one to the log, still has none.
        let lost = match said.devices {
            true => Ok(0),
            false => again.map(|lost| lost & !Self::behind_drivers(&entry)),
        };
        let gone = self.log.bounds(&k, store, self.until);
        let gone = gone.is_ok_and(|b| (b.oldest, b.next) == (2 << EPOCH_AT, 2 << EPOCH_AT));
        // Which of them it was, and who lost their way.
        let line = Line::new()
            .text("root log again")
            .hex(again.unwrap_or(u64::MAX));
        let line = [newer, goes_on, gone]
            .iter()
            .fold(line, |line, so| line.hex(u64::from(*so)));
        line.say(k.gate);
        said.check(
            "log-starts-again",
            lost == Ok(0) && newer && goes_on && gone,
        );
    }
}

/// What the store says of the file that the script spoiled.
const SPOILED_CHUNK: &str = "a blob is not what its name says";
/// And of a superblock whose write or flush had no answer in time.
const UNSURE: &str = "nobody knows if the last change is on the disk";

/// Eight letters of the one that says too much.
const WS: u64 = u64::from_le_bytes([b'w'; 8]);

/// What the log has of all this.
fn logged<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    said: &mut Said<'_, Noted<G>>,
    it: &Supervisor,
    seen: &Seen,
) -> Result<(), Error> {
    let k = root.k;
    let (manages, by) = root.slots.take().ok_or(Error::NoSlot)?;
    let (reads, way) = root.slots.take().ok_or(Error::NoSlot)?;
    let log = it.names.get(LOG).ok_or(Error::NoSlot)?.slot();
    let badge = InstanceBadge::new(1, MAY_READ).ok_or(Error::TooLong)?;
    let own = root.own.root;
    let ask = Rights::WRITE;
    own.mint(&k, it.endpoint.slot(), manages, ask, MANAGER)?;
    own.mint(&k, log, reads, ask, badge.raw())?;
    let until = root.within(AT_MOST);
    let lines = Lines {
        by: Manager(Cap::at(by)),
        log: Reads(Service {
            way: Cap::at(way),
            patience: 0,
        }),
        until,
    };
    lines.checks(root, said, seen);
    for slot in [manages, reads] {
        own.delete(&k, slot)?;
        root.slots.give_back(slot);
    }
    Ok(())
}

/// Whether the machine has any of the devices that the plan's drivers are
/// for. If not, each of those says so when its turn came to be started. That
/// is a minute after the first under a hypervisor that stops for every byte
/// of what this image's kernel says, so it is waited for as long as for
/// the trial to settle.
fn has_devices<G: Gate>(root: &mut Root<'_, Noted<G>>, by: Manager) -> bool {
    let k = root.k;
    let end = root.within(PATIENCE);
    let names = [
        &b"drives"[..],
        b"disk",
        b"disk-of-files",
        b"disk-with-parts",
        b"network",
    ];
    names.iter().any(|name| {
        let Some(entry) = entry_of(&k, by, name, end) else {
            return true;
        };
        while counter() < end {
            let state = by.state(&k, entry, root.within(3_000_000_000));
            match state.map(|s| s.how) {
                Ok(How::Absent) => return false,
                Ok(How::Runs) => return true,
                // It was not its turn yet.
                _ => {}
            }
            let moment = root.within(100_000_000);
            let _ = root.pause(moment);
        }
        true
    })
}

/// Make every check of the supervisor.
pub(crate) fn run<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    said: &mut Said<'_, Noted<G>>,
    loader: &Loader,
    scheduler: &Scheduler,
) -> Result<(), Error> {
    let k = root.k;
    // The tests before this one left times of askers of theirs.
    let end = root.within(1_000_000_000);
    let all = (FIRST_NUMBER, LAST_NUMBER);
    let whole = Way(scheduler.endpoint);
    while whole
        .leave_all_step(&k, all, end)
        .is_ok_and(|left| left != 0)
    {}
    let before = free(root, scheduler);
    let started = root.start_supervisor(loader, scheduler);
    let Some(mut it) = said.done("supervisor-started", started) else {
        return Ok(());
    };
    // How much of its memory is left is said too: its plan can have whole
    // programs in it, and it grows with them.
    said.check("supervisor-has-room", room(root, SUPERVISOR));
    let (index, way) = root.slots.take().ok_or(Error::NoSlot)?;
    let witness = it.names.get(WITNESS).ok_or(Error::NoSlot)?.slot();
    let ask = Rights::WRITE;
    root.own.root.mint(&k, witness, index, ask, 1)?;
    let way: Cap<Endpoint> = Cap::at(way);
    let (manages_at, by) = root.slots.take().ok_or(Error::NoSlot)?;
    let all = it.endpoint.slot();
    root.own.root.mint(&k, all, manages_at, ask, MANAGER)?;
    let by = Manager(Cap::at(by));

    said.devices = has_devices(root, by);
    let first = settled(
        root,
        (way, scheduler, before.unwrap_or(0)),
        (by, said.devices),
    );
    checks(
        said,
        &first,
        [
            "whoever-asks-is-served-by-the-next",
            "who-made-it-stop-is-let-go",
            "who-stops-each-time-is-given-up",
            "who-says-too-much-is-ended",
            "its-times-end-with-a-cell",
            "a-driver-has-its-device",
            "a-disk-is-read-and-written",
            "partitions-are-reached",
            "files-are-read",
            "files-are-changed",
            "a-program-comes-from-the-store",
            "frames-are-carried",
        ],
        true,
    );

    // The kernel says at whose work a cell is, and for whom, by the
    // number that the scheduler gave the time of whoever asks: the one
    // that asks without a pause, and nobody else, is both.
    let [asks, ..] = first.of(ASKS);
    let (place, at) = root.slots.take().ok_or(Error::NoSlot)?;
    root.own
        .root
        .mint(&k, loader.endpoint.slot(), place, ask, ASKER)?;
    let cells = columen_loader::client::Asker(Cap::at(at));
    let mut found = false;
    for n in 0..500u64 {
        // They run while this task waits, for another while each time.
        let moment = root.within(1_000_000u64.saturating_add((n % 16).saturating_mul(170_000)));
        let _ = root.pause(moment);
        found = (1..=it.entries).any(|cell| {
            let at_work = cells.at_work(&k, cell, root.within(1_000_000_000));
            at_work.is_ok_and(|w| asks != 0 && (w.caller, w.whom) == (asks, asks))
        });
        if found {
            break;
        }
    }
    said.check("a-cell-says-at-whose-work-it-is", found);
    root.own.root.delete(&k, place)?;
    root.slots.give_back(place);

    manages(root, said, (&it, way), &first)?;
    logged(root, said, &it, &first)?;
    devices(root, said, (&it, way))?;
    programs(root, said, (&it, way))?;

    // It stops itself, and the next one starts everything anew.
    let heard = make_it_fault(root);
    said.check("supervisor-stops", heard == Ok(true));
    let hz = root.hz();
    let at_once = it.stopped(hz).is_some_and(|at| at <= counter());
    let again = it.again(root);
    if let Err(e) = &again {
        said.why(e);
    }
    said.check("supervisor-starts-again", at_once && again == Ok(()));
    let second = settled(
        root,
        (way, scheduler, before.unwrap_or(0)),
        (by, said.devices),
    );
    checks(
        said,
        &second,
        [
            "served-again",
            "let-go-again",
            "given-up-again",
            "ended-again",
            "times-end-again",
            "device-again",
            "disk-again",
            "partitions-again",
            "files-again",
            "changes-again",
            "program-again",
            "frames-again",
        ],
        false,
    );
    // No number is used twice.
    let numbers = |seen: &Seen| {
        let told = seen.told.iter().map(|[number, ..]| *number);
        let told = told.filter(|number| *number != 0);
        (told.clone().min(), told.max())
    };
    let ((_, last), (next, _)) = (numbers(&first), numbers(&second));
    said.check("no-number-twice", last.is_some() && last < next);

    for slot in [index, manages_at] {
        root.own.root.delete(&k, slot)?;
        root.slots.give_back(slot);
    }
    let entries = it.entries;
    if let Err(e) = crate::lanes::run(root, said, &mut it) {
        said.why(&e);
        said.check("network-supervisor", false);
    }
    let down = it.down(root, scheduler.way);
    if let Err(e) = &down {
        said.why(e);
    }
    let after = free(root, scheduler);
    let count = |free: Option<u64>| free.unwrap_or(u64::MAX);
    let line = Line::new().text("root trial leaves");
    line.hex(count(before)).hex(count(after)).say(k.gate);
    said.check(
        "all-it-started-is-ended",
        entries == 32 && down == Ok(()) && after == before && before.is_some(),
    );
    Ok(())
}
