//! How long the longest steps of the memory manager, the loader and
//! the scheduler take, as their caller sees it: what their reserves
//! are set from (docs/spec/columen-scheduler.md §15). Run in place of
//! the tour by a root task that is built to measure; nothing here is
//! right or wrong.

use crate::tour::{Noted, PROBE_FILE, PROBE_FILE_NAMED};
use crate::Root;
use columen_abi::{Rights, FOREVER};
use columen_loader::client::{New, PART};
use columen_memory::client::Account;
use columen_rt::arch::own::counter;
use columen_rt::cap::{Cap, Endpoint};
use columen_rt::log::Line;
use columen_rt::{Error, Gate};
use columen_scheduler::Class;

/// How often everything is done.
const ROUNDS: usize = 21;
/// The number of the cell that is loaded.
const LOADED: u64 = 6;
/// The most steps of one start or end.
const STEPS: u32 = 10_000;

/// The longest call of one kind in each round.
struct Took {
    name: &'static str,
    counts: [u64; ROUNDS],
}

impl Took {
    const fn of(name: &'static str) -> Took {
        Took {
            name,
            counts: [0; ROUNDS],
        }
    }

    /// Do it, in this round.
    fn call<T>(&mut self, round: usize, what: impl FnOnce() -> T) -> T {
        let from = counter();
        let done = what();
        let took = counter().saturating_sub(from);
        if let Some(most) = self.counts.get_mut(round) {
            *most = took.max(*most);
        }
        done
    }

    /// The least of the rounds, the middle one and the most.
    fn say<G: Gate>(&mut self, gate: &G) {
        self.counts.sort_unstable();
        let mut line = Line::new().text("took ").text(self.name);
        for n in [0, ROUNDS / 2, ROUNDS - 1] {
            line = line.hex(self.counts.get(n).copied().unwrap_or(0));
        }
        line.say(gate);
    }
}

/// Measure, and say it. A line `took` for each kind of call, and
/// `measured` at the end, if it came there.
///
/// # Errors
/// What went wrong, and it was not measured.
pub fn run<G: Gate>(root: &mut Root<'_, Noted<G>>) -> Result<(), Error> {
    // How a call to a server went is not this one's business, but
    // whether it was done.
    let wrong = |n: u64| Error::BadAnswer(n);
    let k = root.k;
    let memory = root.start_memory_manager()?;
    let loader = root.start_loader(&memory)?;
    let scheduler = root.start_scheduler()?;
    let clock = root.clock;
    let rate = clock.and_then(|c| c.rate()).ok_or(wrong(1))?.hz;
    Line::new().text("took rate").hex(rate).say(k.gate);
    let soon = || {
        let at = clock.and_then(|c| c.after(counter(), 2_000_000_000));
        at.unwrap_or(FOREVER)
    };
    let (_, way) = root.slots.take().ok_or(Error::NoSlot)?;
    let (_, time) = root.slots.take().ok_or(Error::NoSlot)?;
    let (chunk_at, chunk) = root.slots.take().ok_or(Error::NoSlot)?;
    let (parent_at, parent) = root.slots.take().ok_or(Error::NoSlot)?;
    let ask = Rights::WRITE.union(Rights::GRANT);
    let endpoint = root.endpoint.slot();
    root.own.root.mint(&k, endpoint, parent_at, ask, LOADED)?;
    let parent: Cap<Endpoint> = Cap::at(parent);

    let [mut open, mut allow, mut get, mut let_go, mut close] = [
        "memory-open",
        "memory-allow",
        "memory-get",
        "memory-let-go",
        "memory-close",
    ]
    .map(Took::of);
    let opener = memory.opener;
    let space = root.space.cap();
    for n in 0..ROUNDS {
        let account = open
            .call(n, || opener.open(&k, 4, way, soon()))
            .map_err(|_| wrong(2))?;
        opener
            .space(&k, account, space, soon())
            .map_err(|_| wrong(3))?;
        let own = Account(Cap::at(way));
        // The first has to be made of a chunk, and the most pages
        // there are in one call.
        let (at, _) = get
            .call(n, || own.get(&k, 256, soon()))
            .map_err(|_| wrong(4))?;
        let_go
            .call(n, || own.let_go(&k, at, soon()))
            .map_err(|_| wrong(5))?;
        own.get(&k, 256, soon()).map_err(|_| wrong(6))?;
        allow
            .call(n, || opener.allow(&k, account, chunk, soon()))
            .map_err(|_| wrong(7))?;
        ended(|| close.call(n, || opener.close(&k, account, soon())).ok()).ok_or(wrong(8))?;
        root.own.root.delete(&k, chunk_at)?;
    }

    let [mut give, mut change, mut state, mut end] = [
        "scheduler-time",
        "scheduler-change",
        "scheduler-state",
        "scheduler-end",
    ]
    .map(Took::of);
    let [mut begin, mut file, mut last, mut start, mut step, mut finish] = [
        "loader-begin",
        "loader-file",
        "loader-file-end",
        "loader-start",
        "loader-step",
        "loader-end",
    ]
    .map(Took::of);
    let it = scheduler.way;
    let new = New {
        limit: 8,
        slot_bits: 5,
        stack_bits: 14,
        account: true,
    };
    let part = rate / 1000;
    let whole = part.saturating_mul(20);
    let asker = loader.asker;
    for n in 0..ROUNDS {
        // On the core with the most room, which is not this one if
        // there are more: the cell only spins.
        let words = (part, whole);
        let one = (1, Class::Deadline);
        give.call(n, || it.time(&k, one, words, None, time, soon()))
            .map_err(|_| wrong(10))?;
        change
            .call(n, || it.change(&k, 1, (part / 2, whole), soon()))
            .map_err(|_| wrong(11))?;
        state
            .call(n, || it.state(&k, 0, soon()))
            .map_err(|_| wrong(12))?;
        begin
            .call(n, || {
                asker.begin(&k, LOADED, &PROBE_FILE_NAMED, &new, soon())
            })
            .map_err(|_| wrong(13))?;
        let mut before = 0u64;
        for bytes in PROBE_FILE.chunks(PART) {
            let sent = u64::try_from(bytes.len()).unwrap_or(0);
            let all = u64::try_from(PROBE_FILE.len()).unwrap_or(0);
            let ends = before.saturating_add(sent) == all;
            let took = if ends { &mut last } else { &mut file };
            took.call(n, || asker.part(&k, LOADED, before, bytes, soon()))
                .map_err(|_| wrong(14))?;
            before = before.saturating_add(sent);
        }
        start
            .call(n, || {
                asker.first(&k, LOADED, (Cap::at(time), false), parent, soon())
            })
            .map_err(|_| wrong(15))?;
        ended(|| step.call(n, || asker.step(&k, LOADED, soon())).ok()).ok_or(wrong(16))?;
        root.own.root.delete(&k, time.index())?;
        end.call(n, || it.end(&k, 1, soon)).map_err(|_| wrong(17))?;
        ended(|| finish.call(n, || asker.end_step(&k, LOADED, soon())).ok()).ok_or(wrong(18))?;
    }
    let all = [
        open, allow, get, let_go, close, give, change, state, end, begin, file, last, start, step,
        finish,
    ];
    for mut took in all {
        took.say(k.gate);
    }
    Line::new().text("measured").say(k.gate);
    Ok(())
}

/// Ask until there is nothing left to do.
fn ended(mut left: impl FnMut() -> Option<u64>) -> Option<()> {
    for _ in 0..STEPS {
        if left()? == 0 {
            return Some(());
        }
    }
    None
}
