//! The boot test of the supervisor (docs/spec/columen-supervisor.md §9):
//! it starts the cells of its trial plan (`columen_supervisor::trial`),
//! and one of those, the witness, says how it went.

use crate::loader::Loader;
use crate::scheduler::Scheduler;
use crate::supervisor::SUPERVISOR;
use crate::tour::{Noted, Said};
use crate::{Event, Root};
use columen_abi::{Error as Status, Rights, FOREVER};
use columen_rt::arch::x86_64::counter;
use columen_rt::cap::{Cap, Endpoint, Kernel};
use columen_rt::ipc::{self, Message};
use columen_rt::log::Line;
use columen_rt::start::INSTRUCTION;
use columen_rt::{Error, Gate};
use columen_scheduler::client::Way;
use columen_scheduler::LAST_NUMBER;
use columen_supervisor::trial::{ASKS, BREAKS, BROKEN, HOLDS, HOPES, LOOK, LOUD, NEVER, ROLES};
use columen_supervisor::FIRST_NUMBER;

/// The witness is the third of the trial's entries that serve.
const WITNESS: usize = 2;
/// How often a cell that stops each time is started.
const STARTS: u64 = 6;
/// The times there are once everything is settled: the supervisor's, that
/// of the one that asks, and the reserves of the store and the witness.
const TIMES: u64 = 4;
/// How long all of them may take, in nanoseconds.
const PATIENCE: u64 = 90_000_000_000;

/// What the witness knows of a cell: the number of the instance that
/// told it last, how often it was told, and four words.
type Told = [u64; 6];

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

    /// Whether everything has come to where it stays.
    fn is_settled(&self) -> bool {
        let [_, _, _, _, last, _] = self.of(ASKS);
        let [_, hoped, ..] = self.of(HOPES);
        let [_, _, loud, ..] = self.of(LOUD);
        let [_, never, ..] = self.of(NEVER);
        last == BROKEN.saturating_add(1)
            && hoped != 0
            && (loud, never) == (STARTS, STARTS)
            && self.times == TIMES
    }
}

fn look<G: Gate>(k: &Kernel<'_, G>, way: Cap<Endpoint>, role: u32, until: u64) -> Told {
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
) -> Seen {
    let k = root.k;
    let (core, clock) = (root.own.core, root.clock);
    let after = |ns| {
        let at = clock.as_ref().and_then(|c| c.after(counter(), ns));
        at.unwrap_or(FOREVER)
    };
    let end = after(PATIENCE);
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
        if seen.is_settled() || counter() >= end {
            let line = Line::new().text("root trial times");
            line.hex(seen.times).say(k.gate);
            for (role, told) in (0u64..).zip(&seen.told) {
                let line = Line::new().text("root trial").hex(role);
                told.iter().fold(line, |line, n| line.hex(*n)).say(k.gate);
            }
            return seen;
        }
        // Nobody has a reason to call the root task meanwhile. What it
        // hears is that something stopped.
        if let Ok(event) = root.next(None, after(20_000_000)) {
            if let Event::Stopped(r) = event {
                let line = Line::new().text("root trial stopped").hex(r.badge);
                let line = line.hex(r.cause).hex(r.instruction).hex(r.address);
                line.say(k.gate);
            }
            return seen;
        }
    }
}

/// How many times there can be more, once those that ended have rested:
/// what one had of its core is taken until its period is over, which is
/// a tenth of a second at most.
fn free<G: Gate>(root: &mut Root<'_, Noted<G>>, scheduler: &Scheduler) -> Option<u64> {
    // Nobody calls: it is a wait.
    let rested = root.within(200_000_000);
    let _ = root.next(None, rested);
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
    let heard = root.next(None, soon.unwrap_or(FOREVER))?;
    Ok(matches!(heard, Event::Stopped(r) if r.badge == SUPERVISOR && r.instruction == 0x10))
}

/// What must be so once everything is settled, whichever supervisor
/// started it.
fn checks<G: Gate>(said: &mut Said<'_, G>, seen: &Seen, names: [&str; 5]) {
    let [served, broken, given_up, loud, times] = names;
    let [_, _, fine, odd, last, _] = seen.of(ASKS);
    // It asks without a pause, and is served by each that comes: the
    // calls that stood in the queue are answered by the next.
    let good = fine > 100 && odd == 0 && last == BROKEN.saturating_add(1);
    said.check(served, good);
    // Whoever is being served when it stops is let go with an error, and
    // it was not started again when it was done.
    let [_, times_told, let_go, epoch, ..] = seen.of(BREAKS);
    said.check(broken, (times_told, let_go, epoch) == (1, BROKEN, 1));
    // One that stops each time is started six times, and then who asks it
    // is told, and does not wait for ever.
    let [_, starts, ..] = seen.of(NEVER);
    let [_, hoped, answers, _, end, _] = seen.of(HOPES);
    said.check(
        given_up,
        starts == STARTS && (hoped, answers, end) == (1, 0, 1),
    );
    let [_, _, starts, answered, ..] = seen.of(LOUD);
    said.check(loud, (starts, answered) == (STARTS, 0));
    // One got a second time and no third, and none is left of it.
    let [_, held, given, more, ..] = seen.of(HOLDS);
    said.check(times, (held, given, more, seen.times) == (1, 1, 0, TIMES));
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
    let (index, way) = root.slots.take().ok_or(Error::NoSlot)?;
    let witness = it.names.get(WITNESS).ok_or(Error::NoSlot)?.slot();
    let ask = Rights::WRITE;
    root.own.root.mint(&k, witness, index, ask, 1)?;
    let way: Cap<Endpoint> = Cap::at(way);

    let first = settled(root, (way, scheduler, before.unwrap_or(0)));
    checks(
        said,
        &first,
        [
            "whoever-asks-is-served-by-the-next",
            "who-made-it-stop-is-let-go",
            "who-stops-each-time-is-given-up",
            "who-says-too-much-is-ended",
            "its-times-end-with-a-cell",
        ],
    );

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
    let second = settled(root, (way, scheduler, before.unwrap_or(0)));
    checks(
        said,
        &second,
        [
            "served-again",
            "let-go-again",
            "given-up-again",
            "ended-again",
            "times-end-again",
        ],
    );
    // No number is used twice.
    let numbers = |seen: &Seen| {
        let told = seen.told.iter().map(|[number, ..]| *number);
        let told = told.filter(|number| *number != 0);
        (told.clone().min(), told.max())
    };
    let ((_, last), (next, _)) = (numbers(&first), numbers(&second));
    said.check("no-number-twice", last.is_some() && last < next);

    root.own.root.delete(&k, index)?;
    root.slots.give_back(index);
    let entries = it.entries;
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
        entries == 8 && down == Ok(()) && after == before && before.is_some(),
    );
    Ok(())
}
