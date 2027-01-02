//! Every call the runtime offers, made once by a real trap, and what
//! came of it: that a call goes into the kernel as the kernel reads
//! it is not to be seen on a host (review R3).
//!
//! Only a test image's kernel can say what it finds, so this is only
//! in a build for one.

use crate::grants::{remove, What};
use crate::loader::{Loader, ASKER, LOADER};
use crate::memory::{Memory, MANAGER, RESERVE};
use crate::scheduler::{Scheduler, SCHEDULER};
use crate::second::{self, ALONE, ANSWERED, GIFT, HERE, LATE, LATE_NANOS, NUMBER, SUM, WORDS};
use crate::starting::{Plan, Time};
use crate::{Event, Root};
use columen_abi::boot::{Function, Object};
use columen_abi::ports::{Ports, Width};
use columen_abi::{
    Access, Error as Status, Fault, Method, ObjectType, Rights, SlotAddr, Transfer, Trap, FOREVER,
    NO_WAIT,
};
use columen_loader::calls::{BEGIN, END, FILE, RETIME};
use columen_loader::client::{Asker, Named, New, No as NoCell, PART};
use columen_memory::calls;
use columen_memory::client::{patiently, Account, No, State};
use columen_place::Image;
use columen_rt::arch::own::{counter, held, hold, nought_then};
use columen_rt::cap::{
    CNode, Cap, DmaDomain, Endpoint, Faults, Frame, Handler, IoPorts, Kernel, Notification,
    PageTable, Place, Reply, Sched, Space as SpaceKind, Thread, Untyped, OFFERED,
};
use columen_rt::ipc::{self, Message};
use columen_rt::log::Line;
use columen_rt::memory::{Space, Untypeds};
use columen_rt::record::Given;
use columen_rt::slots::Slots;
use columen_rt::{Error, Gate, Registers};
use columen_scheduler::client::{No as NoTime, State as Times, Way};
use columen_scheduler::{levels, Asker as Asks, Class, Manifest, Numbers};
use core::sync::atomic::{AtomicBool, Ordering};

/// A gate that notes which methods and traps the kernel said yes to.
pub struct Noted<G: Gate> {
    gate: G,
    methods: [AtomicBool; OFFERED.len()],
    traps: [AtomicBool; TRAPS],
}

/// How many traps there are.
const TRAPS: usize = 7;

impl<G: Gate> Noted<G> {
    /// Over the real one.
    #[must_use]
    pub const fn over(gate: G) -> Noted<G> {
        Noted {
            gate,
            methods: [const { AtomicBool::new(false) }; OFFERED.len()],
            traps: [const { AtomicBool::new(false) }; TRAPS],
        }
    }

    /// This trap was made and succeeded.
    fn note(&self, trap: u64) {
        if let Some(seen) = usize::try_from(trap).ok().and_then(|t| self.traps.get(t)) {
            seen.store(true, Ordering::Relaxed);
        }
    }

    /// The first method that was never done, by its number, and the
    /// first trap.
    fn missing(&self) -> (Option<u16>, Option<usize>) {
        let not = |b: &AtomicBool| !b.load(Ordering::Relaxed);
        let method = OFFERED.iter().zip(&self.methods).find(|(_, b)| not(b));
        (
            method.map(|(m, _)| m.raw()),
            self.traps.iter().position(not),
        )
    }
}

impl<G: Gate> Gate for Noted<G> {
    fn enter(&self, r: &mut Registers) {
        let (trap, info) = (r.trap, r.info);
        self.gate.enter(r);
        // The kernel's marks on a served receive are above the
        // status.
        if r.trap & 0xffff_ffff != 0 {
            return;
        }
        self.note(trap);
        if trap != Trap::Call.raw() {
            return;
        }
        let done = OFFERED
            .iter()
            .position(|m| u64::from(m.raw()) == info & 0xffff);
        if let Some(seen) = done.and_then(|n| self.methods.get(n)) {
            seen.store(true, Ordering::Relaxed);
        }
    }
}

/// How each check went, said as it is made.
pub(crate) struct Said<'g, G: Gate> {
    gate: &'g G,
    failed: u64,
    /// Whether the machine has any of the devices that the trial's drivers
    /// are for.
    pub(crate) devices: bool,
}

impl<G: Gate> Said<'_, G> {
    pub(crate) fn check(&mut self, name: &str, good: bool) {
        let line = Line::new().text("root ").text(name);
        if good {
            line.text(" ok").say(self.gate);
        } else {
            self.failed = self.failed.saturating_add(1);
            line.text(" FAILED").say(self.gate);
        }
    }

    /// Checks that can't be made on a machine without what they are of. The
    /// script that knows its machine wants each check by its name, so there
    /// this is as good as a failure.
    pub(crate) fn left_out(&self, names: &[&str]) {
        for name in names {
            let line = Line::new().text("root ").text(name);
            line.text(" left out").say(self.gate);
        }
    }

    /// A step that is to succeed; the reason it did not is said on a
    /// line before.
    pub(crate) fn done<T>(&mut self, name: &str, result: Result<T, Error>) -> Option<T> {
        if let Err(e) = &result {
            self.why(e);
        }
        self.check(name, result.is_ok());
        result.ok()
    }

    pub(crate) fn why(&self, e: &Error) {
        let (word, number) = match e {
            Error::Kernel(e) => ("kernel", u64::from(e.raw())),
            Error::Spent(e) => ("spent", u64::from(e.raw())),
            Error::Unknown(n) => ("unknown", *n),
            Error::BadAnswer(n) => ("answer", *n),
            Error::NoSlot => ("no-slot", 0),
            Error::NoBuffer => ("no-buffer", 0),
            Error::TooLong => ("too-long", 0),
            _ => ("other", 0),
        };
        Line::new()
            .text("root why ")
            .text(word)
            .hex(number)
            .say(self.gate);
    }
}

fn refused<T>(result: &Result<T, Error>, with: Status) -> bool {
    matches!(result, Err(Error::Kernel(e)) if *e == with)
}

/// The number the tour's own memory is in the ledger under.
const TOUR: u64 = 3;
/// Its memory, as a power of two of bytes.
const TOUR_BITS: u8 = 20;
/// Where it maps, far from everything else, in a last table of its
/// own.
const TOUR_AT: u64 = 0x7000_0000;

/// Make every check. How many failed.
pub fn run<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    objects: &[Option<Object>],
    device: Option<Function>,
) -> u64 {
    let gate = root.k.gate;
    let mut said = Said {
        gate,
        failed: 0,
        devices: true,
    };
    let seed = root.seed.words();
    said.check("seed", seed.iter().all(|w| *w != 0));
    // What the second thread is to touch: a word of the root task's
    // static data, and in a second life the random words the kernel
    // drew for it, which are on its stack.
    let data = u64::try_from((&raw const ALONE).addr()).unwrap_or(0);
    exchange(root, &mut said, objects, data);
    let seed = u64::try_from(root.seed.words().as_ptr().addr()).unwrap_or(0);
    let ended = once_more(root, objects, seed);
    said.check("seed-is-its-own", ended == Ok(true));
    if let Err(e) = memory(root, &mut said) {
        said.why(&e);
        said.check("memory", false);
    }
    if let Err(e) = own_program(root, &mut said) {
        said.why(&e);
        said.check("cell", false);
    }
    if let Err(e) = tour(root, &mut said, device) {
        said.why(&e);
        said.check("tour", false);
    }
    if let Err(e) = ports(root, &mut said) {
        said.why(&e);
        said.check("port-range", false);
    }
    // Everything the tour made was made from its own memory.
    let k = root.k;
    let back = root.grants.take_back(&k, TOUR);
    said.check("tour-taken-back", back == Ok(1));
    if device.is_some() {
        let (method, trap) = gate.missing();
        if let Some(method) = method {
            let name = Method::from_raw(method).map_or("?", Method::name);
            Line::new().text("root not-made ").text(name).say(gate);
        }
        said.check("every-method", method.is_none());
        said.check("every-trap", trap.is_none());
    }
    said.failed
}

impl<G: Gate> Root<'_, G> {
    /// Leave the core for good: the end of the run.
    pub fn leave(&mut self) {
        let _ = self.own.thread.suspend(&self.k);
    }
}

/// The second thread's call, its answer, its fault and its end.
fn exchange<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    said: &mut Said<'_, Noted<G>>,
    objects: &[Option<Object>],
    touched: u64,
) {
    if said
        .done("second-started", second::start(root, objects))
        .is_none()
    {
        return;
    }
    // Two seconds from now: a second thread that never comes is said
    // to have failed and does not hang the run.
    let clock = root.clock;
    let soon = || clock.and_then(|c| c.after(counter(), 2_000_000_000));
    said.check("clock", soon().is_some());
    let soon = || soon().unwrap_or(FOREVER);
    let sent = root.next(None, soon());
    let held = root.reply.meeting(&root.k);
    let came = matches!(sent, Ok(Event::Called(m)) if m.badge == NUMBER && m.label == HERE && m.words == 0);
    if came {
        // Made at the second thread's gate and not at this one.
        root.k.gate.note(Trap::Send.raw());
    }
    said.check("second-sent", came && held == Ok(0));
    let mut answer = [0u64; ANSWERED];
    let mut whole = false;
    if let Some(Event::Called(call)) = said.done("second-heard", root.next(None, soon())) {
        whole = call.badge == NUMBER && call.label == SUM && usize::from(call.words) == WORDS;
        for (n, word) in answer.iter_mut().enumerate().take(WORDS) {
            *word = call.word(&root.k, n).unwrap_or(0);
        }
        whole = whole && answer == [1, 2, 3, 4, 5, 6, 7, 8, 9, 0, 0];
        let holds = root.reply.meeting(&root.k);
        said.check("second-held", holds.is_ok_and(|n| n != 0));
    }
    said.check("second-called", whole);
    let sum = answer.iter().fold(0u64, |a, b| a.wrapping_add(*b));
    if let Some(first) = answer.first_mut() {
        *first = sum;
    }
    if let Some(more) = answer.get_mut(WORDS..) {
        more.copy_from_slice(&[touched, root.nanos(LATE_NANOS)]);
    }
    let message = Message {
        label: SUM,
        words: &answer,
        caps: &[],
    };
    let k = root.k;
    let asked = root.next(Some(&message), soon());
    let late = matches!(asked, Ok(Event::Called(m)) if m.badge == NUMBER && m.label == LATE);
    said.check("second-asked", late && gone(root, soon()));
    // Its caller has gone, and calls again at once: what the late
    // answer was to hand over nobody has (review finding C-RT-5).
    let had = root.grants.of(NUMBER).count();
    let given = root.grants.give(&k, NUMBER, root.endpoint, Rights::READ);
    let gift = given.map(|g| [(g.slot(), Transfer::Copy(Rights::READ))]);
    let there = root.grants.of(NUMBER).count();
    let gift = gift.unwrap_or([(SlotAddr::root(0), Transfer::Give)]);
    let message = Message {
        label: LATE,
        words: &[],
        caps: &gift,
    };
    let asked = root.next(Some(&message), soon());
    let asked = matches!(asked, Ok(Event::Called(m)) if m.badge == NUMBER && m.label == GIFT);
    said.check(
        "late-gift-is-not-given",
        asked
            && there == had.wrapping_add(1)
            && root.unsettled == 0
            && root.grants.of(NUMBER).count() == had,
    );
    // Its answer hands over a grant, and the second thread takes
    // nothing: the ledger is to say afterwards that it has nothing
    // more than before, and the grant's slot is to be free.
    let had = root.grants.of(NUMBER).count();
    let given = root.grants.give(&k, NUMBER, root.endpoint, Rights::READ);
    let gift = given.map(|g| [(g.slot(), Transfer::Copy(Rights::READ))]);
    let there = root.grants.of(NUMBER).count();
    let gift = gift.unwrap_or([(SlotAddr::root(0), Transfer::Give)]);
    let message = Message {
        label: GIFT,
        words: &[],
        caps: &gift,
    };
    let event = said.done("second-faulted", root.next(Some(&message), soon()));
    let slot = gift.first().map(|g| g.0);
    let again = root.grants.give(&k, NUMBER, root.endpoint, Rights::READ);
    said.check(
        "gift-not-taken-is-not-given",
        there == had.wrapping_add(1)
            && root.unsettled == 0
            && again.is_ok_and(|g| Some(g.slot()) == slot)
            && root.grants.of(NUMBER).count() == there,
    );
    let expected = matches!(event, Some(Event::Stopped(report))
        if report.badge == NUMBER
            && report.fault == Some(Fault::Page)
            && report.address == touched
            && report.count == 1);
    said.check("second-fault-is-its-own", expected);
    if let Some(cell) = root.cell(NUMBER).copied() {
        let faults = cell.thread.read_faults(&k);
        said.check(
            "second-faults-read",
            faults.is_ok_and(|f| (f.count, f.heard) == (1, true)),
        );
        // Its time was taken: there is nothing left to take.
        said.check(
            "second-has-no-time",
            refused(&cell.sched.unbind(&k), Status::NotMapped),
        );
        let had = root.grants.of(NUMBER).count();
        let taken = root.take_down(NUMBER);
        said.check(
            "second-taken-down",
            had > 4 && taken == Ok(had) && root.grants.of(NUMBER).count() == 0,
        );
        // Its thread went with its memory, and the slot of its parts
        // is empty.
        let left = cell.thread.suspend(&k);
        said.check(
            "second-is-gone",
            refused(&left, Status::EmptySlot) || refused(&left, Status::InvalidSlot),
        );
    }
    // The endpoint itself is untouched: only the grant was taken.
    let quiet = root.next(None, NO_WAIT);
    said.check(
        "endpoint-still-there",
        refused(&quiet, Status::NotReady) || refused(&quiet, Status::TimedOut),
    );
    let lost = root.reply.lost(&k);
    said.check("nobody-lost", lost.is_ok());
}

/// Wait until the caller that is held has gone, or until `deadline`:
/// whether it has.
fn gone<G: Gate>(root: &Root<'_, G>, deadline: u64) -> bool {
    while counter() < deadline {
        if root.reply.meeting(&root.k) == Ok(0) {
            return true;
        }
        ipc::yield_now(&root.k);
    }
    false
}

/// The second thread once more, with nothing said on the way: whether
/// it ends by touching `touched`.
fn once_more<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    objects: &[Option<Object>],
    touched: u64,
) -> Result<bool, Error> {
    let clock = root.clock;
    let soon = || {
        clock
            .and_then(|c| c.after(counter(), 2_000_000_000))
            .unwrap_or(FOREVER)
    };
    second::start(root, objects)?;
    root.next(None, soon())?;
    root.next(None, soon())?;
    let late = root.nanos(LATE_NANOS);
    let words: [u64; ANSWERED] = [45, 2, 3, 4, 5, 6, 7, 8, 9, touched, late];
    let sum = Message {
        label: SUM,
        words: &words,
        caps: &[],
    };
    root.next(Some(&sum), soon())?;
    if !gone(root, soon()) {
        return Ok(false);
    }
    root.next(Some(&Message::empty(LATE)), soon())?;
    let k = root.k;
    let grant = root.grants.give(&k, NUMBER, root.endpoint, Rights::READ)?;
    let gift = [(grant.slot(), Transfer::Copy(Rights::READ))];
    let gift = Message {
        label: GIFT,
        words: &[],
        caps: &gift,
    };
    let event = root.next(Some(&gift), soon())?;
    root.take_down(NUMBER)?;
    Ok(matches!(event, Event::Stopped(r) if r.fault == Some(Fault::Page) && r.address == touched))
}

include!(concat!(env!("OUT_DIR"), "/PROBE.rs"));

/// Whether this is the probe's call with everything of it as it is to
/// be: `number` twice, and in these slots of its CNode something and
/// in no other.
fn whole_probe<G: Gate>(
    root: &Root<'_, Noted<G>>,
    heard: &Result<Event, Error>,
    number: u64,
    slots: u64,
) -> bool {
    // The constants of the program, worked out here once more.
    let mut word = 1u64;
    let mut read = 0u64;
    for n in 0..700u32 {
        word = word.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
        read = read.wrapping_add(word.rotate_left(n & 63));
    }
    matches!(heard, Ok(Event::Called(m)) if m.badge == number
        && m.label == 1
        && m.words == 7
        && m.first == [number, 0x1234, 0x1235, 0, read, 1]
        && m.word(&root.k, 6) == Some(slots))
}

/// A cell with a program of its own (`columen-probe`): it finds its
/// record, its constants, its data and its noughts as they are to
/// be, in a second life as in the first; and a cell that cannot be
/// made leaves nothing.
fn own_program<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    said: &mut Said<'_, Noted<G>>,
) -> Result<(), Error> {
    const CELL: u64 = 4;
    let plan = Plan {
        number: CELL,
        image: &PROBE,
        memory_bits: 20,
        stack_bits: 14,
        slot_bits: 3,
        time: root.own_time((1 << 20, 1 << 21)),
        given: &[],
    };
    let clock = root.clock;
    let soon = || {
        clock
            .and_then(|c| c.after(counter(), 2_000_000_000))
            .unwrap_or(FOREVER)
    };
    let free = root.slots.free();
    for (started, whole, ended) in [
        ("cell-started", "cell-is-whole", "cell-ends"),
        (
            "cell-started-again",
            "cell-begins-afresh",
            "cell-ends-again",
        ),
    ] {
        if said.done(started, root.start(&plan)).is_none() {
            return Ok(());
        }
        let heard = root.next(None, soon());
        said.check(whole, whole_probe(root, &heard, CELL, 0b10));
        let end = root.next(Some(&Message::empty(1)), soon());
        let own = matches!(end, Ok(Event::Stopped(r)) if r.badge == CELL
            && r.fault == Some(Fault::UndefinedInstruction)
            && PROBE.segments.iter().any(|s| s.access == Access::Exec
                && r.instruction.checked_sub(s.at).is_some_and(|n| n < s.size)));
        // The number is taken while the cell is there, stopped or not,
        // and what it has is not touched by who asks for it again.
        let had = root.grants.of(CELL).count();
        let twice = root.start(&plan) == Err(Error::NoSlot);
        let kept = had != 0 && root.grants.of(CELL).count() == had;
        let down = root.take_down(CELL) == Ok(had);
        said.check(
            ended,
            own && twice && kept && down && root.slots.free() == free,
        );
    }
    // Memory for some of the cell and not all of it: at each size it
    // fails at another point.
    let mut nothing = true;
    let mut failed = 0u32;
    for memory_bits in 12..17 {
        let small = Plan {
            memory_bits,
            ..plan
        };
        failed = failed.saturating_add(u32::from(refused(&root.start(&small), Status::NoMemory)));
        nothing = nothing
            && root.grants.of(CELL).count() == 0
            && root.slots.free() == free
            && root.cell(CELL).is_none();
    }
    said.check(
        "half-a-cell-leaves-nothing",
        nothing && failed == 5 && root.unsettled == 0,
    );
    Ok(())
}

/// An error of the memory manager's client as one of the runtime's.
fn no(e: No) -> Error {
    match e {
        No::Call(e) => e,
        No::Answer(label) => Error::BadAnswer(u64::from(label)),
        No::Refused => Error::BadAnswer(1),
        No::Limit => Error::BadAnswer(2),
        No::Later => Error::BadAnswer(3),
        No::Failed(e) => Error::BadAnswer(e << 8 | 4),
    }
}

/// The memory manager, asked by the root task itself, as an opener
/// and as a cell, and by a cell that is closed while it is there.
fn memory<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    said: &mut Said<'_, Noted<G>>,
) -> Result<(), Error> {
    let k = root.k;
    // Each block's 2 MiB pieces, less the one the kernel's headers
    // are in.
    let blocks = root.rest.iter().flat_map(|rest| rest.0.blocks());
    let there: u64 = blocks
        .map(|(_, bits)| 1u64.checked_shl(u32::from(bits)).unwrap_or(0) >> 21)
        .map(|pieces| pieces.saturating_sub(1))
        .sum();
    let started = root.start_memory_manager();
    let Some(it) = said.done("memory-started", started) else {
        return Ok(());
    };
    said.check("memory-has-room", room(root, MANAGER));
    let clock = root.clock;
    let soon = || {
        clock
            .and_then(|c| c.after(counter(), 2_000_000_000))
            .unwrap_or(FOREVER)
    };
    let opener = it.opener;
    let whole = opener.state(&k, soon()).map_err(no)?;
    let all = whole.all;
    Line::new()
        .text("root memory chunks")
        .hex(all)
        .text(" beyond")
        .hex(it.beyond)
        .text(" left")
        .hex(u64::try_from(it.left_out).unwrap_or(u64::MAX))
        .say(k.gate);
    said.check(
        "memory-state",
        whole
            == State {
                all: it.chunks,
                free: it.chunks,
                promised: 0,
                chunk_bits: 21,
                lost: 0,
                stuck: 0,
            }
            && all == there
            && all >= 4
            && (it.beyond, it.left_out) == (0, 0),
    );
    let (way_slot, way) = root.slots.take().ok_or(Error::NoSlot)?;
    let (chunk_slot, chunk) = root.slots.take().ok_or(Error::NoSlot)?;
    said.check(
        "no-more-than-there-is",
        opener.open(&k, all.saturating_add(1), way, soon()) == Err(No::Limit),
    );
    let opened = opener.open(&k, 2, way, soon()).map_err(no);
    let Some(account) = said.done("account-opened", opened) else {
        return Ok(());
    };
    let own = Account(Cap::at(way));
    said.check(
        "no-pages-without-a-space",
        own.get(&k, 1, soon()) == Err(No::Refused),
    );
    let space = root.space.cap();
    let given = opener.space(&k, account, space, soon()).map_err(no);
    said.done("account-space", given);

    // The same chunk twice: written the first time, nought again.
    let mut same = [0u64; 2];
    let mut nought = true;
    for at in &mut same {
        let (first, pages) = own.get(&k, 100, soon()).map_err(no)?;
        // SAFETY: the memory manager just mapped so many pages there
        // for the root task, which has nothing else in that part of
        // its address space.
        nought = nought && pages == 100 && unsafe { nought_then(first, 51_200, 0x77) };
        own.let_go(&k, first, soon()).map_err(no)?;
        *at = first;
    }
    said.check(
        "pages-come-nought",
        nought && same[0] == same[1] && same[0] != 0,
    );
    let mut got = [0u64; 8];
    let mut end = Ok((0, 0));
    for at in &mut got {
        end = own.get(&k, 256, soon());
        let Ok((first, _)) = end else { break };
        *at = first;
    }
    said.check(
        "limit-is-met",
        end == Err(No::Limit) && own.held(&k, soon()) == Ok((2, 2)),
    );
    let mut gone = Ok(());
    for at in got.iter().filter(|at| **at != 0) {
        gone = gone.and(own.let_go(&k, *at, soon()));
    }
    let twice = own.let_go(&k, got[0], soon());
    said.check(
        "pages-let-go",
        gone == Ok(()) && twice == Err(No::Refused) && own.held(&k, soon()) == Ok((0, 2)),
    );
    let allowed = patiently(&k, || opener.allow(&k, account, chunk, soon()));
    let made = if allowed == Ok(21) {
        Untypeds::of(Cap::at(chunk), 21).make::<Frame, _, 8>(&k, &mut root.slots, 20)
    } else {
        Err(no(No::Refused))
    };
    said.check("chunk-is-the-cells", made.is_ok());

    said.check("nonsense-is-refused", nonsense(&k, &it, own, space, soon()));
    // A caller that names no slot is not given the account, and
    // nobody has it.
    let blind = Message {
        label: calls::OPEN,
        words: &[3],
        caps: &[],
    };
    let blind = ipc::call(&k, opener.0, &blind, soon());
    let now = opener.state(&k, soon()).map_err(no)?;
    said.check(
        "account-not-taken-is-not-there",
        refused(&blind, Status::NotAccepted)
            && now.promised == 2
            && now.free.checked_add(1) == Some(all),
    );

    // Closing takes back what the cell has and made.
    let closed = opener.end(&k, account, soon());
    let empty = |slot| {
        let left = Cap::<Untyped>::at(slot).retype(&k, ObjectType::Frame, 12, &[slot]);
        refused(&left, Status::EmptySlot)
    };
    let shut = own.held(&k, soon()) == Err(No::Call(Error::Kernel(Status::EmptySlot)));
    let frame = made.map_or(way, Cap::slot);
    let after = opener.state(&k, soon()).map_err(no)?;
    said.check(
        "account-closed",
        closed == Ok(()) && shut && empty(chunk) && empty(frame) && after == whole,
    );
    root.slots.give_back(frame.index());

    // More than it has rows for, each with a page of the root task's
    // address space.
    let mut fine = 0u32;
    for _ in 0..300 {
        let one = (|| {
            let account = opener.open(&k, 1, way, soon())?;
            opener.space(&k, account, space, soon())?;
            own.get(&k, 1, soon())?;
            opener.end(&k, account, soon())
        })();
        fine = fine.saturating_add(u32::from(one.is_ok()));
    }
    let after = opener.state(&k, soon()).map_err(no)?;
    said.check("accounts-come-and-go", fine == 300 && after == whole);

    // Every chunk there is into one account, which has each that was
    // received and no other: the manager is never wrong about what
    // became of an answer.
    let account = opener.open(&k, all, way, soon()).map_err(no)?;
    let before = emptied(root)?;
    let mut had = 0u64;
    let mut end = Ok(21);
    while end == Ok(21) && had <= all {
        end = patiently(&k, || opener.allow(&k, account, chunk, soon()));
        if end.is_ok() {
            had = had.saturating_add(1);
            root.own.root.delete(&k, chunk_slot)?;
        }
    }
    let row = emptied(root)?.saturating_sub(before);
    Line::new()
        .text("root row of")
        .hex(had)
        .text(" emptied")
        .hex(row)
        .say(k.gate);
    said.check("a-row-of-chunks-uses-no-reserve", row == 0);
    let full = opener.state(&k, soon()).map_err(no)?;
    // A step a chunk, each with a deadline of its own.
    let ended = (0..all.saturating_mul(100)).any(|_| opener.close(&k, account, soon()) == Ok(0));
    let after = opener.state(&k, soon()).map_err(no)?;
    said.check(
        "every-chunk-can-be-had",
        had == all && end == Err(No::Limit) && full.free == 0 && ended && after == whole,
    );

    // Before and after what takes a reserve away on purpose.
    reserves(root);
    said.check(
        "a-row-of-calls-waits-for-no-period",
        in_a_row(root, &it, way, soon)?,
    );
    let mut hogs = hogged(root, &it, way, soon);
    for _ in 1..SLOW_TRIES {
        if hogs != Ok(false) {
            break;
        }
        hogs = hogged(root, &it, way, soon);
    }
    said.check("who-takes-nothing-holds-nobody-up", hogs == Ok(true));
    said.check(
        "two-cut-callers-wait-a-period",
        (0..8).any(|_| two_cut(root, &it, way, soon) == Ok(true)),
    );
    let kept = moved(root, soon);
    said.check("moved-in-a-call-and-all-is-kept", kept == Ok(true));

    reserves(root);

    taken_from(root, said, &it, way, soon)?;
    let after = opener.state(&k, soon()).map_err(no)?;
    said.check("all-is-back", after == whole);
    if let Err(e) = loading(root, said, &it) {
        said.why(&e);
        said.check("loading", false);
    }
    root.slots.give_back(way_slot);
    root.slots.give_back(chunk_slot);
    Ok(())
}

/// How often the memory manager's reserve ran out.
fn emptied<G: Gate>(root: &Root<'_, Noted<G>>) -> Result<u64, Error> {
    let sched = root.cell(MANAGER).ok_or(Error::NoSlot)?.sched;
    sched.consumed(&root.k).map(|has| has.emptied)
}

/// Calls in a row, each second one of which hands something over: the
/// memory manager is on its callers' time for all of it. It has the
/// budget it always has, of a period so long that a caller who waits
/// for one is seen. None does.
fn in_a_row<G: Gate>(
    root: &Root<'_, Noted<G>>,
    it: &Memory,
    way: SlotAddr,
    soon: impl Fn() -> u64,
) -> Result<bool, Error> {
    /// How many accounts are opened and ended, one after the other.
    const TURNS: u32 = 25;
    /// How often an account's end is asked for at most.
    const ASKED: u32 = 100;
    let k = root.k;
    let sched = root.cell(MANAGER).ok_or(Error::NoSlot)?.sched;
    let (budget, usual) = root.counts(RESERVE);
    // The period meanwhile, eight of its own.
    let long = usual.saturating_mul(8);
    let reserve = |period| root.give_time(sched, (budget, period));
    let before = it.opener.state(&k, soon()).map_err(no)?;
    reserve(long)?;
    let mut longest = 0u64;
    let mut ended = 0u32;
    for _ in 0..TURNS {
        let asked = counter();
        let account = it.opener.open(&k, 1, way, soon()).map_err(no)?;
        longest = longest.max(counter().saturating_sub(asked));
        for _ in 0..ASKED {
            let asked = counter();
            let left = it.opener.close(&k, account, soon()).map_err(no)?;
            longest = longest.max(counter().saturating_sub(asked));
            if left == 0 {
                ended = ended.saturating_add(1);
                break;
            }
        }
    }
    reserve(usual)?;
    Line::new()
        .text("root longest wait")
        .hex(longest)
        .text(" of")
        .hex(long)
        .say(k.gate);
    let after = it.opener.state(&k, soon()).map_err(no)?;
    Ok(longest < long / 4 && ended == TURNS && after == before)
}

/// A cell with an opener's way in opens accounts without a pause and
/// says no place for them, so that whoever asks next pays for taking
/// each back. The root task is above it, sleeps for a while, always
/// another, and calls: at worst the cell's request is just being done
/// and its answer is to be settled then. None of its calls waits for a
/// period of the memory manager's reserve, which is made long enough
/// to be seen, and that never runs out. In the end nothing is left.
fn hogged<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    it: &Memory,
    way: SlotAddr,
    soon: impl Fn() -> u64,
) -> Result<bool, Error> {
    const CELL: u64 = 5;
    const WAY: u32 = 2;
    /// What makes the probe do this.
    const HOG: u64 = 3;
    /// How many accounts it opens at least, while the root task makes
    /// so many calls.
    const OPENED: u64 = 64;
    const ROUNDS: u64 = 200;
    let k = root.k;
    let sched = root.cell(MANAGER).ok_or(Error::NoSlot)?.sched;
    let before = it.opener.state(&k, soon()).map_err(no)?;
    let (budget, usual) = root.counts(RESERVE);
    let long = usual.saturating_mul(8);
    let ask = Rights::WRITE.union(Rights::GRANT);
    root.give_time(sched, (budget, long))?;
    let own = root.own.thread;
    own.set_priority(&k, levels::ROOT, own)?;
    let clock = root.clock;
    let mut longest = [0u64; 2];
    let [mut opened, mut dry] = [0u64; 2];
    // First with nobody else there, then beside it.
    for (n, longest) in longest.iter_mut().enumerate() {
        if n == 1 {
            root.make_cell(CELL, 20, 3, |root, new| {
                let to = root.grants.give(&k, CELL, it.endpoint, ask)?;
                new.cnode
                    .mint(&k, to.slot(), WAY, ask, calls::OPENER | CELL)?;
                let plan = Plan {
                    number: CELL,
                    image: &PROBE,
                    memory_bits: 20,
                    stack_bits: 14,
                    slot_bits: 3,
                    // All of the core when nobody else runs: its time never
                    // runs out in the middle of a call.
                    time: root.own_time((1 << 26, 1 << 26)),
                    given: &[(Given::Service, WAY, HOG)],
                };
                root.fill(new, &plan)
            })?;
        }
        let ran_out = emptied(root)?;
        let mut first = 0u64;
        for turn in 0..ROUNDS {
            let wait = turn.saturating_mul(173_000).checked_rem(1_000_000);
            let wait = wait.unwrap_or(0).saturating_add(100_000);
            let until = clock.and_then(|c| c.after(counter(), wait));
            match root.next(None, until.unwrap_or(FOREVER)) {
                Err(Error::Kernel(Status::TimedOut)) => {}
                _ => return Err(Error::BadAnswer(turn)),
            }
            let asked = counter();
            it.opener.state(&k, soon()).map_err(no)?;
            *longest = (*longest).max(counter().saturating_sub(asked));
            if turn == 0 || turn.saturating_add(1) == ROUNDS {
                // Accounts are numbered in their order.
                let number = patiently(&k, || it.opener.open(&k, 1, way, soon())).map_err(no)?;
                it.opener.end(&k, number, soon()).map_err(no)?;
                opened = number.saturating_sub(first);
                first = number;
            }
        }
        dry = emptied(root)?.saturating_sub(ran_out);
    }
    own.set_priority(&k, 0, own)?;
    root.take_down(CELL)?;
    root.give_time(sched, (budget, usual))?;
    let after = it.opener.state(&k, soon()).map_err(no)?;
    let [alone, beside] = longest;
    Line::new()
        .text("root hog")
        .hex(alone)
        .hex(beside)
        .text(" of")
        .hex(long)
        .text(" n")
        .hex(opened)
        .text(" dry")
        .hex(dry)
        .say(k.gate);
    Ok(beside < long / 16 && opened > OPENED && dry == 0 && after == before)
}

/// Two callers go away in the middle of a long call each, in one period
/// of the memory manager's reserve. That is made to hold one such call
/// and a half: the first ends on it at once, and the second when the
/// next period has begun, as whoever comes after them sees. (With a
/// budget of just one call the second would not always end in the next
/// period either: what is left of it then is all of one but for what
/// the reserve was overrun by, which is owed, finding C-B-11.)
///
/// A machine with something else to do takes longer for the same call
/// from one time to the next: one try of a few has to come out so. A
/// processor needs one, and `scripts/columen-cells-smoke.sh` holds a
/// boot under KVM to that.
fn two_cut<G: Gate>(
    root: &Root<'_, Noted<G>>,
    it: &Memory,
    way: SlotAddr,
    soon: impl Fn() -> u64,
) -> Result<bool, Error> {
    const PAGES: u64 = 256;
    let k = root.k;
    let sched = root.cell(MANAGER).ok_or(Error::NoSlot)?.sched;
    let before = it.opener.state(&k, soon()).map_err(no)?;
    let account = it.opener.open(&k, 8, way, soon()).map_err(no)?;
    let own = Account(Cap::at(way));
    let space = root.space.cap();
    it.opener.space(&k, account, space, soon()).map_err(no)?;
    // How long the longest call takes, which leaves nothing to undo if
    // nobody hears the answer: the least of three.
    let mut long = u64::MAX;
    for _ in 0..3 {
        let (at, _) = own.get(&k, PAGES, soon()).map_err(no)?;
        let asked = counter();
        own.let_go(&k, at, soon()).map_err(no)?;
        long = long.min(counter().saturating_sub(asked));
    }
    let budget = long.saturating_add(long / 2);
    let period = budget.saturating_mul(8);
    let (one, _) = own.get(&k, PAGES, soon()).map_err(no)?;
    let (other, _) = own.get(&k, PAGES, soon()).map_err(no)?;
    root.give_time(sched, (budget, period))?;
    let mut waits = [0u64; 2];
    let mut cut = true;
    for (wait, at) in waits.iter_mut().zip([one, other]) {
        let asked = counter();
        let gone = own.let_go(&k, at, asked.saturating_add(long / 8));
        cut = cut && gone == Err(No::Call(Error::Kernel(Status::TimedOut)));
        it.opener.state(&k, soon()).map_err(no)?;
        *wait = counter().saturating_sub(asked);
    }
    root.give_time(sched, root.counts(RESERVE))?;
    it.opener.end(&k, account, soon()).map_err(no)?;
    let after = it.opener.state(&k, soon()).map_err(no)?;
    let [first, second] = waits;
    Line::new()
        .text("root cut waits")
        .hex(first)
        .hex(second)
        .text(" of")
        .hex(period)
        .say(k.gate);
    // The second has about half a call left, and that is not enough.
    Ok(cut
        && after == before
        && first < period / 2
        && second > period / 2
        && second < period.saturating_add(long.saturating_mul(2)))
}

/// A server whose reserve is on another core is called from this one,
/// and the call given up in its middle; then it is called again at once.
/// It ends the first call over there and is back here for the second,
/// round after round, and has what it kept in a vector register and in
/// memory each time, as this task has what it kept. That it was over
/// there, every other round says: this task is above it and does not
/// wait then, so that on this core the server would not go on.
fn moved<G: Gate>(root: &mut Root<'_, Noted<G>>, soon: impl Fn() -> u64) -> Result<bool, Error> {
    const CELL: u64 = 5;
    const SERVES: u32 = 2;
    const REPLY: u32 = 3;
    /// What makes the probe do this.
    const KEEPER: u64 = 4;
    const ROUNDS: u64 = 16;
    let k = root.k;
    let change = Rights::READ.union(Rights::WRITE);
    let mut server = None;
    root.make_cell(CELL, 20, 3, |root, new| {
        let serves: Cap<Endpoint> = new.memory.make(&k, &mut new.slots, 0)?;
        let reply: Cap<Reply> = new.memory.make(&k, &mut new.slots, 0)?;
        new.cnode.copy(&k, serves.slot(), SERVES, change)?;
        new.cnode.copy(&k, reply.slot(), REPLY, change)?;
        server = Some(serves);
        let (budget, period) = root.counts((4000, 8000));
        let plan = Plan {
            number: CELL,
            image: &PROBE,
            memory_bits: 20,
            stack_bits: 14,
            slot_bits: 3,
            time: Time::Reserve(budget, period),
            given: &[(Given::Serves, SERVES, 0), (Given::Service, REPLY, KEEPER)],
        };
        root.fill(new, &plan)
    })?;
    let server = server.ok_or(Error::NoSlot)?;
    let sched = root.cell(CELL).ok_or(Error::NoSlot)?.sched;
    let ask = |word: u64, counts, deadline| {
        let words = &[word, counts];
        let call = Message {
            label: 1,
            words,
            caps: &[],
        };
        ipc::call(&k, server, &call, deadline).map(|answer| {
            let [odd, asked, ..] = answer.first;
            (odd, asked == word)
        })
    };
    // Once in peace: from its answer on it waits, and nobody runs on
    // its reserve, which can go to its core.
    let mut fine = ask(2, 0, soon()) == Ok((0, true));
    let there = root.core_after(1);
    root.give_time_on(sched, root.counts((4000, 8000)), there)?;
    let long = root.counts((1000, 0)).0;
    let me = root.own.thread;
    me.set_priority(&k, levels::ROOT, me)?;
    // More than a look at the counter.
    let enough = long / 13;
    let (mut least, mut odd) = (u64::MAX, 0);
    for n in 1..=ROUNDS {
        let own = n.wrapping_mul(0x5851_f42d_4c95_7f2d);
        let before = sched.consumed(&k)?;
        hold(own);
        // Far more than there is time for. Where the machine under it
        // brings the end of the wait late, the server would else be done
        // by then, on this task's time, with nothing left to do there.
        let work = long.saturating_mul(8);
        let cut = ask(own ^ 1, work, counter().saturating_add(long / 4));
        fine = fine && held() == own;
        if n.is_multiple_of(2) {
            // Its core can begin late too: that is waited for, but not
            // for ever.
            let from = counter();
            let ran = loop {
                let ran = sched.consumed(&k)?.since(before);
                let waited = counter().saturating_sub(from);
                if ran > enough || waited > long.saturating_mul(20) {
                    break ran;
                }
                core::hint::spin_loop();
            };
            least = least.min(ran);
        }
        hold(!own);
        let next = ask(own ^ 2, 0, soon());
        fine = fine && held() == !own;
        fine = fine && cut == Err(Error::Kernel(Status::TimedOut));
        odd = next.map_or(u64::MAX, |(odd, _)| odd);
        fine = fine && next == Ok((0, true));
    }
    me.set_priority(&k, 0, me)?;
    root.take_down(CELL)?;
    Line::new()
        .text("root moved to")
        .hex(there.into())
        .text(" for")
        .hex(least)
        .text(" of")
        .hex(long)
        .text(" odd")
        .hex(odd)
        .say(k.gate);
    Ok(fine && there != root.own.core && least > enough)
}

/// How much of the memory cell `number` is made from is left: it is
/// all taken here, piece by piece, and each piece let go
/// at once, which gives none of it back.
pub(crate) fn room<G: Gate>(root: &mut Root<'_, Noted<G>>, number: u64) -> bool {
    let k = root.k;
    let memory = root.grants.of(number).find_map(|row| match row.what {
        What::Memory(bits) => Some((root.grants.at(&row)?, bits)),
        _ => None,
    });
    let (Some((block, bits)), Some((index, slot))) = (memory, root.slots.take()) else {
        return false;
    };
    let mut left = 0u64;
    for piece in (12..bits).rev() {
        let block = Untypeds::of(Cap::at(block), bits);
        while block.make_at::<Untyped, _>(&k, slot, piece).is_ok() {
            left = left.saturating_add(1u64.checked_shl(u32::from(piece)).unwrap_or(0));
            if root.own.root.delete(&k, index).is_err() {
                return false;
            }
        }
    }
    root.slots.give_back(index);
    Line::new()
        .text("root room of")
        .hex(number)
        .text(" left")
        .hex(left)
        .text(" of")
        .hex(1u64.checked_shl(u32::from(bits)).unwrap_or(0))
        .say(k.gate);
    left != 0
}

/// What is no call of the caller's: whether each is refused, and the
/// memory manager still answers.
fn nonsense<G: Gate>(
    k: &Kernel<'_, G>,
    it: &Memory,
    own: Account,
    space: Cap<SpaceKind>,
    deadline: u64,
) -> bool {
    let ask = |to: Cap<Endpoint>, label, words: &[u64], caps: &[(SlotAddr, Transfer)]| {
        ipc::call(k, to, &Message { label, words, caps }, deadline)
    };
    let refused_by_it = [
        ask(own.0, calls::OPEN, &[1], &[]),
        ask(own.0, calls::CLOSE, &[1], &[]),
        ask(own.0, calls::STATE, &[], &[]),
        ask(own.0, calls::GET, &[], &[]),
        ask(own.0, calls::GET, &[0], &[]),
        ask(own.0, calls::GET, &[257], &[]),
        ask(own.0, calls::GET, &[1; 9], &[]),
        ask(own.0, calls::LET_GO, &[0], &[]),
        ask(own.0, calls::LET_GO, &[u64::MAX], &[]),
        ask(own.0, calls::LET_GO, &[columen_memory::REGION], &[]),
        ask(own.0, 999, &[1], &[]),
        ask(it.opener.0, calls::GET, &[1], &[]),
        ask(it.opener.0, calls::CLOSE, &[0], &[]),
        ask(it.opener.0, calls::ALLOW, &[u64::MAX], &[]),
        ask(it.opener.0, calls::SPACE, &[1], &[]),
        // No badge at all.
        ask(it.endpoint, calls::HELD, &[], &[]),
        // An address space nobody asked for.
        ask(
            it.opener.0,
            calls::STATE,
            &[1],
            &[(space.slot(), Transfer::Copy(Rights::READ))],
        ),
    ];
    // What it takes no capability of, the kernel refuses; and an
    // account's cell can send none.
    let endpoint = [(it.endpoint.slot(), Transfer::Copy(Rights::WRITE))];
    let kind = ask(it.opener.0, calls::SPACE, &[1], &endpoint);
    let sent = ask(own.0, calls::HELD, &[], &endpoint);
    refused_by_it
        .iter()
        .all(|a| a.is_ok_and(|a| a.label == calls::REFUSED && a.words == 0))
        && refused(&kind, Status::NotAccepted)
        && refused(&sent, Status::NoRights)
        && it.opener.state(k, deadline).is_ok()
}

/// A cell of its own gets pages; its account is closed while it is
/// there, and the pages are its no longer.
fn taken_from<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    said: &mut Said<'_, Noted<G>>,
    it: &Memory,
    way: SlotAddr,
    soon: impl Fn() -> u64,
) -> Result<(), Error> {
    const CELL: u64 = 5;
    const OWN: u32 = 2;
    let k = root.k;
    let account = it.opener.open(&k, 1, way, soon()).map_err(no)?;
    let made = root.make_cell(CELL, 20, 3, |root, new| {
        let space = new.space.cap();
        it.opener.space(&k, account, space, soon()).map_err(no)?;
        new.cnode.move_in(&k, way, OWN)?;
        let plan = Plan {
            number: CELL,
            image: &PROBE,
            memory_bits: 20,
            stack_bits: 14,
            slot_bits: 3,
            time: root.own_time((1 << 20, 1 << 21)),
            given: &[(Given::Account, OWN, account)],
        };
        root.fill(new, &plan)
    });
    said.done("cell-with-an-account", made);
    let heard = root.next(None, soon());
    let at = match heard {
        Ok(Event::Called(m)) if m.badge == CELL && m.label == 2 => m.first,
        _ => [0; 6],
    };
    said.check(
        "cell-has-pages",
        at[0] >= columen_memory::REGION && at[1] == 3 && at[2] == 1,
    );
    let closed = it.opener.end(&k, account, soon());
    let end = root.next(Some(&Message::empty(1)), soon());
    let lost = matches!(end, Ok(Event::Stopped(r)) if r.badge == CELL
        && r.fault == Some(Fault::Page) && r.address == at[0]);
    let down = root.take_down(CELL).is_ok();
    said.check("pages-are-taken-from-it", closed == Ok(()) && lost && down);
    Ok(())
}

include!(concat!(env!("OUT_DIR"), "/PROBE_FILE.rs"));

/// The number of the cells the loader starts, as the root task names
/// them and as their calls are badged.
const LOADED: u64 = 6;
/// The answer after which the probe goes on for ever.
const STAY: u16 = 9;
/// The label of the answer after which it works at a pace.
const PACE: u16 = 7;
/// What the loader is told of each.
const NEW: New = New {
    limit: 2,
    slot_bits: 5,
    stack_bits: 14,
    account: false,
};

/// To the probe, in the number of a service: the rest of the number is how
/// many counts of the time counter a millisecond has.
const A_MILLI: u64 = 1 << 62;

/// What the root task starts cells through the loader with: their
/// time's memory, slots for the time and for their way back.
struct Bench {
    loader: Loader,
    memory: Untypeds,
    time: SlotAddr,
    parent: Cap<Endpoint>,
}

impl Bench {
    /// The probe as a cell of the loader's, on time that the root task
    /// gives it: its account's number.
    fn start<G: Gate>(
        &self,
        root: &Root<'_, Noted<G>>,
        account: bool,
        soon: impl Fn() -> u64,
    ) -> Result<u64, NoCell> {
        let time: Cap<Sched> = self
            .memory
            .make_at(&root.k, self.time, 0)
            .map_err(NoCell::Call)?;
        root.give_time(time, root.pair((1 << 20, 1 << 21)))
            .map_err(NoCell::Call)?;
        self.start_on(root, account, soon)
    }

    /// The probe as a cell of the loader's, with a service and a chunk
    /// of memory if it has no account, on the time in slot `time`: its
    /// account's number.
    fn start_on<G: Gate>(
        &self,
        root: &Root<'_, Noted<G>>,
        account: bool,
        soon: impl Fn() -> u64,
    ) -> Result<u64, NoCell> {
        let (k, asker) = (root.k, self.loader.asker);
        let new = New { account, ..NEW };
        let (number, _) = asker.begin(&k, LOADED, &PROBE_FILE_NAMED, &new, soon())?;
        asker.file(&k, LOADED, PROBE_FILE, &soon)?;
        if !account {
            let service = (self.parent.slot(), Rights::WRITE);
            asker.give(&k, LOADED, (Given::Service, 1), service, soon())?;
            asker.memory(&k, LOADED, soon())?;
        }
        let time = Cap::at(self.time);
        asker.start(&k, LOADED, (time, false), self.parent, &soon)?;
        // The loader has the time now, and nobody else.
        let deleted = root.own.root.delete(&k, self.time.index());
        deleted.map_err(NoCell::Call)?;
        Ok(number)
    }

    /// The probe as a cell of this number, with one endpoint and what
    /// that is for, on the time in slot `time`. One that serves has
    /// memory for its Reply object, and the time as its reserve.
    fn start_with<G: Gate>(
        &self,
        root: &Root<'_, Noted<G>>,
        cell: u64,
        (what, number, slot, rights): (Given, u64, SlotAddr, Rights),
        parent: Cap<Endpoint>,
        soon: impl Fn() -> u64,
    ) -> Result<(), NoCell> {
        let (k, asker) = (root.k, self.loader.asker);
        let serves = what == Given::Serves;
        asker.begin(&k, cell, &PROBE_FILE_NAMED, &NEW, soon())?;
        asker.file(&k, cell, PROBE_FILE, &soon)?;
        asker.give(&k, cell, (what, number), (slot, rights), soon())?;
        if !serves {
            // What a millisecond is there, by a way it has already.
            let milli = (Given::Service, A_MILLI | root.nanos(1_000_000));
            asker.give(&k, cell, milli, (slot, rights), soon())?;
        }
        if serves {
            asker.memory(&k, cell, soon())?;
        }
        asker.start(&k, cell, (Cap::at(self.time), serves), parent, &soon)?;
        let deleted = root.own.root.delete(&k, self.time.index());
        deleted.map_err(NoCell::Call)
    }

    /// The probe's file with byte `at` another, as far as the loader
    /// takes it under this name.
    fn damaged<G: Gate>(
        &self,
        root: &Root<'_, Noted<G>>,
        (at, byte): (usize, u8),
        named: &Named,
        soon: impl Fn() -> u64,
    ) -> Result<(), NoCell> {
        let (k, asker) = (root.k, self.loader.asker);
        asker.begin(&k, LOADED, named, &NEW, soon())?;
        let mut before = 0usize;
        for part in PROBE_FILE.chunks(PART) {
            let mut bytes = [0u8; PART];
            for (n, (to, from)) in bytes.iter_mut().zip(part).enumerate() {
                *to = if before.checked_add(n) == Some(at) {
                    byte
                } else {
                    *from
                };
            }
            let part = bytes.get(..part.len()).unwrap_or(&[]);
            let went = u64::try_from(before).unwrap_or(0);
            asker.part(&k, LOADED, went, part, soon())?;
            before = before.saturating_add(part.len());
        }
        Ok(())
    }
}

/// An error of the loader's client as one of the runtime's.
fn not(e: NoCell) -> Error {
    match e {
        NoCell::Call(e) => e,
        NoCell::Answer(label) => Error::BadAnswer(u64::from(label)),
        NoCell::Refused => Error::BadAnswer(1),
        NoCell::Limit => Error::BadAnswer(2),
        NoCell::NotAllowed => Error::BadAnswer(3),
        NoCell::NoEnd => Error::BadAnswer(5),
        NoCell::Failed(e) => Error::BadAnswer(e << 8 | 4),
    }
}

/// The loader: it starts the probe from its file, ends it, refuses
/// what is not on its list or is no program, and what it started
/// outlasts it.
fn loading<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    said: &mut Said<'_, Noted<G>>,
    it: &Memory,
) -> Result<(), Error> {
    let k = root.k;
    let started = root.start_loader(it);
    let Some(loader) = said.done("loader-started", started) else {
        return Ok(());
    };
    said.check("loader-has-room", room(root, LOADER));
    let clock = root.clock;
    let within = |ns| {
        let at = clock.and_then(|c| c.after(counter(), ns));
        at.unwrap_or(FOREVER)
    };
    let soon = || within(2_000_000_000);
    let asker = loader.asker;
    let memory: Cap<Untyped> = root.memory.make(&k, &mut root.slots, 12)?;
    let (_, time) = root.slots.take().ok_or(Error::NoSlot)?;
    let (parent, parent_at) = root.slots.take().ok_or(Error::NoSlot)?;
    let ask = Rights::WRITE.union(Rights::GRANT);
    root.own
        .root
        .mint(&k, root.endpoint.slot(), parent, ask, LOADED)?;
    let bench = Bench {
        loader,
        memory: Untypeds::of(memory, 12),
        time,
        parent: Cap::at(parent_at),
    };
    let before = it.opener.state(&k, soon()).map_err(no)?;
    let none = |k: &Kernel<'_, Noted<G>>| {
        asker.state(k, soon()) == Ok((0, 64, 0)) && it.opener.state(k, soon()) == Ok(before)
    };
    said.check("loader-state", loader.cells == 64 && none(&k));

    let began = bench.start(root, false, soon).map_err(not);
    if said.done("program-loaded", began).is_none() {
        let _ = asker.end(&k, LOADED, soon);
        return Ok(());
    }
    let heard = root.next(None, soon());
    // Its way back, the service and the chunk.
    said.check(
        "loaded-cell-is-whole",
        whole_probe(root, &heard, LOADED, 0b1110),
    );
    let end = root.next(Some(&Message::empty(1)), soon());
    said.check(
        "loaded-cells-fault-is-heard",
        matches!(end, Ok(Event::Stranger(r)) if r.badge == LOADED
            && r.fault == Some(Fault::UndefinedInstruction)),
    );
    let there = asker.state(&k, soon()) == Ok((1, 63, 0));
    let ended = asker.end(&k, LOADED, soon);
    said.check("loaded-cell-ended", there && ended == Ok(()) && none(&k));

    let account = bench.start(root, true, soon).map_err(not)?;
    let heard = root.next(None, soon());
    said.check(
        "loaded-cell-has-pages",
        matches!(heard, Ok(Event::Called(m)) if m.badge == LOADED && m.label == 2
            && m.first[0] >= columen_memory::REGION && m.first[1] == 3 && m.first[2] == 1),
    );
    let heard = root.next(Some(&Message::empty(1)), soon());
    let whole = whole_probe(root, &heard, LOADED, 0b110);
    // It goes on: neither a call nor a fault comes.
    let quiet = |heard: Result<Event, Error>| refused(&heard, Status::TimedOut);
    let on = quiet(root.next(Some(&Message::empty(STAY)), within(5_000_000)));
    let ended = asker.end(&k, LOADED, soon);
    let gone = quiet(root.next(None, within(5_000_000)));
    said.check(
        "ended-while-it-runs",
        account != 0 && whole && on && ended == Ok(()) && gone && none(&k),
    );

    let last = PROBE_FILE.len().saturating_sub(1);
    let bit = PROBE_FILE.last().map_or(0, |b| b ^ 1);
    let changed = bench.damaged(root, (last, bit), &PROBE_FILE_NAMED, soon);
    let ended = asker.end(&k, LOADED, soon);
    said.check(
        "one-bit-changed-is-refused",
        changed == Err(NoCell::NotAllowed) && ended == Ok(()) && none(&k),
    );
    // On the list, with its first segment to be written and run.
    let both = bench.damaged(root, WRITTEN_AND_RUN, &WRITTEN_AND_RUN_NAMED, soon);
    let ended = asker.end(&k, LOADED, soon);
    said.check(
        "written-and-run-is-refused",
        both == Err(NoCell::NotAllowed) && ended == Ok(()) && none(&k),
    );

    // More than it has rows for: ended with half a file, or running.
    let mut fine = 0u32;
    for n in 0..300u32 {
        let one = if n.checked_rem(15) == Some(0) {
            let began = bench.start(root, false, soon);
            let heard = root.next(None, soon());
            began.is_ok() && whole_probe(root, &heard, LOADED, 0b1110)
        } else {
            let began = asker.begin(&k, LOADED, &PROBE_FILE_NAMED, &NEW, soon());
            let part = PROBE_FILE.get(..PART).unwrap_or(&[]);
            began.is_ok() && asker.part(&k, LOADED, 0, part, soon()).is_ok()
        };
        let ended = asker.end(&k, LOADED, soon);
        fine = fine.saturating_add(u32::from(one && ended == Ok(())));
    }
    said.check("loaded-cells-come-and-go", fine == 300 && none(&k));

    let cut = cut_short(root, &loader, soon, none);
    said.done("time-taken-in-the-middle", cut);
    let cut = retimed_short(root, &bench, soon);
    said.done("other-time-though-cut-short", cut);
    // A quarter, as without a change. The kernel's own count has one
    // long budget more at most, in every try. What is seen from here
    // has whatever else the machine did as well: the least of three.
    let mut quarter = false;
    for _ in 0..3 {
        let part = to_and_fro(root, &bench, soon);
        let (seen, charged) = part.unwrap_or((0, 0));
        let line = Line::new().text("root to and fro").hex(seen).hex(charged);
        line.text(" of 3e8").say(k.gate);
        quarter = (200..340).contains(&seen);
        if !(200..270).contains(&charged) {
            quarter = false;
            break;
        }
        if quarter {
            break;
        }
    }
    said.check("budget-changed-to-and-fro", quarter);

    if let Err(e) = giving(root, said, &bench, soon) {
        said.why(&e);
        said.check("giving", false);
    }

    // It stops, and what it started runs on, until the root task ends
    // that by its own way to the memory manager.
    let account = bench.start(root, false, soon).map_err(not)?;
    let thread = root.cell(LOADER).map(|cell| cell.thread);
    let stopped = thread.is_some_and(|thread| thread.suspend(&k).is_ok());
    let deaf = asker.state(&k, within(5_000_000)).is_err();
    let heard = root.next(None, soon());
    let whole = whole_probe(root, &heard, LOADED, 0b1110);
    let on = quiet(root.next(Some(&Message::empty(STAY)), within(5_000_000)));
    said.check("cells-outlast-the-loader", stopped && deaf && whole && on);
    let ended = it.opener.end(&k, account, soon());
    let back = it.opener.state(&k, soon()) == Ok(before);
    let had = root.grants.of(LOADER).count();
    let down = had > 5 && root.take_down(LOADER) == Ok(had);
    said.check("ended-without-the-loader", ended == Ok(()) && back && down);
    for slot in [
        asker.0.slot(),
        loader.endpoint.slot(),
        parent_at,
        memory.slot(),
    ] {
        root.own.root.delete(&k, slot.index())?;
        root.slots.give_back(slot.index());
    }
    root.slots.give_back(time.index());
    Ok(())
}

/// The scheduler: cells the loader starts run on times it gives, on
/// this core and on another; a time that ends is gone from a cell that
/// runs; and what it gave is used also while it is stopped, until it
/// is started again.
fn giving<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    said: &mut Said<'_, Noted<G>>,
    bench: &Bench,
    soon: impl Fn() -> u64,
) -> Result<(), Error> {
    let k = root.k;
    let here = root.own.core;
    let rate = root.clock.and_then(|c| c.rate()).map(|r| r.hz);
    let milli = rate.ok_or(Error::NoSlot)? / 1000;
    let cores = u64::from(root.cores.count);
    // Each server has its reserve on a core of its own from this one on, and
    // the numbers here are for a core with one of them: on a machine with
    // fewer than three, this says why those that follow are others.
    let runs = (0..root.cores.count)
        .filter(|core| root.runs(*core))
        .count();
    said.check("three-cores-at-least", runs >= 3);
    cheat(root, bench, CALLER)?;
    let started = root.start_scheduler();
    let Some(it) = said.done("scheduler-started", started) else {
        return Ok(());
    };
    said.check("scheduler-has-room", room(root, SCHEDULER));
    let state = |k: &Kernel<'_, Noted<G>>, core| it.way.state(k, core, soon());
    let free = |own, free, times| {
        Ok(Times {
            own,
            free,
            times,
            more: 64u64.saturating_sub(times),
            cores,
            untold: 0,
        })
    };
    // A 16th of this core is out, rounded up, and a tenth of every core
    // is the front's: of 75.
    let whole = free(0, 58, 0);
    let refused_now = root.give_time(Cap::at(bench.time), (0, 0));
    said.check(
        "scheduler-state",
        it.times == 64
            && state(&k, here) == whole
            && state(&k, root.cores.count) == Err(NoTime::Refused)
            && refused(&refused_now, Status::NoRights),
    );

    // Five of twenty milliseconds, on this core.
    let period = milli.saturating_mul(20);
    let ask_of = |it: &Scheduler, k: &Kernel<'_, Noted<G>>, n, core| {
        let deadline = (n, Class::Deadline);
        it.way.time(
            k,
            deadline,
            (milli.saturating_mul(5), period),
            core,
            bench.time,
            soon(),
        )
    };
    let ask = |k: &Kernel<'_, Noted<G>>, n, core| ask_of(&it, k, n, core);
    let given = ask(&k, 1, Some(here));
    // 33 parts are one more than there are, and a number is given
    // once. Both answers would come into an empty slot.
    let (spare, spare_at) = root.slots.take().ok_or(Error::NoSlot)?;
    let time = |n, budget, core| {
        let deadline = (n, Class::Deadline);
        it.way
            .time(&k, deadline, (budget, period), core, spare_at, soon())
    };
    let too_much = time(2, milli.saturating_mul(65) / 10, Some(here));
    let twice = time(1, milli, None);
    root.slots.give_back(spare);
    said.check(
        "time-is-given",
        given == Ok(here)
            && state(&k, here) == free(26, 32, 1)
            && twice == Err(NoTime::Refused)
            && too_much == Err(NoTime::Limit),
    );
    bench.start_on(root, false, &soon).map_err(not)?;
    let heard = root.next(None, soon());
    said.check(
        "cell-on-a-given-time",
        whole_probe(root, &heard, LOADED, 0b1110),
    );
    let quiet = |heard: Result<Event, Error>| refused(&heard, Status::TimedOut);
    let stays = quiet(root.next(Some(&Message::empty(STAY)), NO_WAIT.saturating_add(1)));
    // It takes all it is given, and no more, before the change and
    // after it.
    // The least of three: a machine that has something else to do
    // meanwhile only adds to it. The upper limits are wide for that.
    // What the kernel charged (review finding C-SC-5) is asked for in
    // `to_and_fro`: here the context is the scheduler's.
    let part = |k: &Kernel<'_, Noted<G>>| {
        let once = || away(k, milli.saturating_mul(200), milli / 2);
        once().min(once()).min(once())
    };
    // Where a host took so much that even the least is over the limit, it
    // is looked at again: a time that is too long is so each time.
    let under = |k: &Kernel<'_, Noted<G>>, most| {
        (1..SLOW_TRIES).fold(part(k), |least, tries| {
            if least < most {
                return least;
            }
            let line = Line::new().text("root away, again");
            line.hex(u64::from(tries)).hex(least).say(k.gate);
            least.min(part(k))
        })
    };
    let some = under(&k, 340);
    let changed = it
        .way
        .change(&k, 1, (milli.saturating_mul(13) / 2, period), soon());
    let more = under(&k, 420);
    let ended = it.way.end(&k, 1, &soon);
    let none = part(&k);
    let parts = |a, b, c| {
        let line = Line::new().text("root away").hex(a).text(" then").hex(b);
        line.text(" then").hex(c).text(" of 3e8").say(k.gate);
    };
    parts(some, more, none);
    said.check("budget-is-kept", stays && (200..340).contains(&some));
    said.check(
        "time-is-changed",
        changed == Ok(()) && (300..420).contains(&more) && more > some.saturating_add(30),
    );
    said.check("time-is-taken", ended == Ok(()) && none < 50);
    bench.loader.asker.end(&k, LOADED, &soon).map_err(not)?;
    said.check("time-is-free-again", state(&k, here) == whole);

    // On another core, where one of the servers has its reserve.
    let there = root.core_after(1);
    let given = ask(&k, 2, Some(there));
    bench.start_on(root, false, &soon).map_err(not)?;
    let heard = root.next(None, soon());
    said.check(
        "cell-on-another-core",
        there != here
            && given == Ok(there)
            && state(&k, there) == free(26, 26, 1)
            && state(&k, here) == free(0, 58, 1)
            && whole_probe(root, &heard, LOADED, 0b1110),
    );
    // It is ended by its time alone, before it is answered.
    let ended = it.way.end(&k, 2, &soon);
    let gone = bench.loader.asker.end(&k, LOADED, &soon);
    said.check("ended-on-another-core", ended == Ok(()) && gone == Ok(()));

    // It stops. What it gave goes on, until it is started again.
    let given = ask(&k, 3, Some(here));
    bench.start_on(root, false, &soon).map_err(not)?;
    let heard = root.next(None, soon());
    let whole_one = whole_probe(root, &heard, LOADED, 0b1110);
    let stays = quiet(root.next(Some(&Message::empty(STAY)), NO_WAIT.saturating_add(1)));
    let thread = root.cell(SCHEDULER).map(|cell| cell.thread);
    let stopped = thread.is_some_and(|thread| thread.suspend(&k).is_ok());
    let at = root
        .clock
        .and_then(|c| c.after(counter(), 5_000_000))
        .unwrap_or(FOREVER);
    let deaf = it.way.state(&k, here, at).is_err();
    let on = part(&k);
    said.check(
        "times-outlast-the-scheduler",
        given == Ok(here) && whole_one && stays && stopped && deaf && (200..340).contains(&on),
    );
    let it = it.again(root)?;
    let off = part(&k);
    parts(on, off, 0);
    let state = it.way.state(&k, here, soon());
    said.check("scheduler-starts-again", state == whole && off < 50);

    // The cell stands still without a time: its asker gets it another.
    let given = ask_of(&it, &k, 1, Some(here));
    let time = Cap::at(bench.time);
    let retimed = bench.loader.asker.retime(&k, LOADED, (time, None), soon());
    let back = part(&k);
    parts(off, back, 0);
    said.check(
        "cell-goes-on-with-another-time",
        given == Ok(here) && retimed == Ok(()) && (200..340).contains(&back),
    );
    bench.loader.asker.end(&k, LOADED, &soon).map_err(not)?;
    let ended = it.way.end(&k, 1, &soon);
    said.check("time-ends-with-the-cell", ended == Ok(()));

    // One that shares, and always has work, waits for this task, and
    // takes the core when it is no higher.
    let slice = milli.saturating_mul(4);
    let shared = (3, Class::Shared);
    let given = it
        .way
        .time(&k, shared, (slice, slice), Some(here), bench.time, soon());
    bench.start_on(root, false, &soon).map_err(not)?;
    let heard = root.next(None, soon());
    let whole_one = whole_probe(root, &heard, LOADED, 0b1110);
    let stays = quiet(root.next(Some(&Message::empty(STAY)), NO_WAIT.saturating_add(1)));
    let own = root.own.thread;
    let above = part(&k);
    own.set_priority(&k, levels::SHARED, own)?;
    let beside = part(&k);
    own.set_priority(&k, levels::ROOT, own)?;
    parts(above, beside, 0);
    bench.loader.asker.end(&k, LOADED, &soon).map_err(not)?;
    let ended = it.way.end(&k, 3, &soon);
    said.check(
        "who-shares-waits-for-the-root-task",
        given == Ok(here) && whole_one && stays && above < 50 && beside > 500 && ended == Ok(()),
    );

    in_front(said, root, bench, (&it, milli), &soon)?;
    let chosen = chosen(root, bench, (&it, milli), &soon);
    if let Err(e) = &chosen {
        said.why(e);
    }
    said.check("only-who-is-chosen-is-in-front", chosen == Ok(true));
    let half = |part: &u64| (440..=560).contains(part);
    let mut first = by_app(root, bench, (&it, milli, None), &soon);
    for _ in 1..SLOW_TRIES {
        if !matches!(&first, Ok(ran) if !half(ran)) {
            break;
        }
        first = by_app(root, bench, (&it, milli, None), &soon);
    }
    if let Err(e) = &first {
        said.why(e);
    }
    said.check("an-app-has-one-share", first.is_ok_and(|part| half(&part)));
    // One of four that calls servers without a pause has a quarter as
    // well: each slice that ends while a server works on it is a turn
    // (scheduler's note §26), also where one call takes several, as one
    // through two servers does in the software machine.
    for (how, name) in [
        (2, "who-calls-two-servers-has-its-share"),
        (7, "who-calls-a-server-has-its-share"),
        (8, "who-calls-and-works-has-its-share"),
        (CHEATS, "who-starts-again-has-its-share"),
    ] {
        let part = by_app(root, bench, (&it, milli, Some(how)), &soon);
        if let Err(e) = &part {
            said.why(e);
        }
        said.check(name, part.is_ok_and(|part| (220..=280).contains(&part)));
    }
    // One that breaks its calls off has the loader go on on its reserve
    // for it, and that is charged to its time (scheduler's note §27): so
    // it has no more than the others here, and what it is charged for each
    // call is looked at by itself.
    let share = by_app(root, bench, (&it, milli, Some(CUTS_OFF)), &soon);
    if let Err(e) = &share {
        said.why(e);
    }
    let cuts = cut_in_turn(root, bench, (&it, milli), &soon);
    if let Err(e) = &cuts {
        said.why(e);
    }
    let share = share.is_ok_and(|part| part <= 280);
    let pays = cuts.is_ok_and(|cuts| pays(&k, cuts));
    said.check("who-breaks-off-pays-for-it", share && pays);

    // A deadline beside this task, which works without a pause at the
    // level of the programs that share, and calls the loader.
    let ask = |n| ask_of(&it, &k, n, Some(here));
    let kept = |[rounds, missed, longest, odd, ..]: [u64; 6]| {
        let line = Line::new().text("root paced").hex(rounds).hex(missed);
        line.hex(longest).text(" of").hex(period).say(k.gate);
        (rounds, missed, odd)
    };
    // A machine that itself stands still for longer than the budget has
    // to spare makes it miss, as a fault would. So it has three tries,
    // each is printed, and one without a miss is asked for.
    let mut clean = false;
    for n in [4, 6, 7] {
        let given = ask(n);
        let work = (milli.saturating_mul(3), period);
        let paced = paced(root, bench, work, levels::SHARED, &soon);
        if let Err(e) = &paced {
            said.why(e);
        }
        let paced = paced.map(kept);
        let ended = it.way.end(&k, n, &soon);
        // What it had is free when its period is over.
        let over = quiet(root.next(None, counter().saturating_add(period)));
        let whole = matches!(paced, Ok((ROUNDS, _, 0)));
        let missed = paced.map_or(ROUNDS, |(_, missed, _)| missed);
        clean = given == Ok(here) && whole && ended == Ok(()) && over && missed == 0;
        if clean || !whole {
            break;
        }
    }
    said.check("deadline-is-kept-beside-busy-ones", clean);
    // And if this task is above it, it is late, and says so. (A call of
    // this task's would let it run: the servers are below it.)
    let given = ask(5);
    let late = self::paced(root, bench, (milli.saturating_mul(3), period), 63, &soon);
    if let Err(e) = &late {
        said.why(e);
    }
    let late = late.map(kept);
    let ended = it.way.end(&k, 5, &soon);
    said.check(
        "a-late-one-is-seen",
        given == Ok(here)
            && late.is_ok_and(|(rounds, missed, _)| rounds == ROUNDS && missed > 0)
            && ended == Ok(()),
    );
    if let Err(e) = crate::trial::run(root, said, &bench.loader, &it) {
        said.why(&e);
        said.check("supervisor", false);
    }
    for core in 0..root.cores.count {
        let spent = it.interrupt_time(&k, core).unwrap_or(u64::MAX);
        let line = Line::new().text("root interrupts").hex(u64::from(core));
        line.hex(spent).text(" of").hex(counter()).say(k.gate);
    }
    reserves(root);
    it.down(root)
}

/// A time in front (scheduler's note §22): its thread is an ordinary
/// one until its asker is in front, and quick then for as long as its
/// small budget goes, and never held when that is used.
fn in_front<G: Gate>(
    said: &mut Said<'_, Noted<G>>,
    root: &mut Root<'_, Noted<G>>,
    bench: &Bench,
    (it, milli): (&Scheduler, u64),
    soon: impl Fn() -> u64,
) -> Result<(), Error> {
    let (k, here) = (root.k, root.own.core);
    let slice = milli.saturating_mul(4);
    let ask = |n| {
        let front = (n, Class::Front);
        it.way
            .time(&k, front, (slice, slice), Some(here), bench.time, soon())
    };
    // One that always has work takes the core from this task, which only
    // lets others run: with the small budget alone it would be a tenth.
    let given = ask(1);
    bench.start_on(root, false, &soon).map_err(not)?;
    let heard = root.next(None, soon());
    let whole_one = whole_probe(root, &heard, LOADED, 0b1110);
    let stays = root.next(Some(&Message::empty(STAY)), NO_WAIT.saturating_add(1));
    // Other words, while the kernel has the two as a pair.
    let slice = milli.saturating_mul(3);
    let changed = it.way.change(&k, 1, (slice, slice), soon());
    let own = root.own.thread;
    own.set_priority(&k, levels::SHARED, own)?;
    let beside = away(&k, milli.saturating_mul(200), milli / 2);
    own.set_priority(&k, levels::ROOT, own)?;
    let line = Line::new().text("root goes on").hex(beside);
    line.text(" of 3e8").say(k.gate);
    bench.loader.asker.end(&k, LOADED, &soon).map_err(not)?;
    let ended = it.way.end(&k, 1, &soon);
    said.check(
        "goes-on-past-its-small-budget",
        given == Ok(here)
            && whole_one
            && refused(&stays, Status::TimedOut)
            && changed == Ok(())
            && beside > 500
            && ended == Ok(()),
    );

    // The way of whoever says who is in front, and somebody who is.
    let (slot, at) = root.slots.take().ok_or(Error::NoSlot)?;
    let says = Asks::chooser(2).badge();
    let other = Asks::new(3, &[Class::Front], 0, 0).badge();
    let ask_rights = Rights::WRITE.union(Rights::GRANT);
    let root_slots = root.own.root;
    root_slots.mint(&k, it.endpoint.slot(), slot, ask_rights, says)?;
    let shell = Way(Cap::at(at));
    said.check(
        "nobody-puts-itself-in-front",
        it.way.front(&k, Some(it.badge), soon()) == Err(NoTime::Refused)
            && shell.front(&k, Some(says), soon()) == Err(NoTime::Refused)
            && shell.front(&k, Some(other), soon()) == Ok(true),
    );

    // A quarter of a millisecond of work in every twenty, beside this
    // task, which always has work and gives nobody a turn: once while
    // another is in front, and then in front, which comes a period
    // after it is said and without another call. The best of three: a
    // machine that has something else to do for longer than the small
    // budget has the cell go on beside this task, and wait for it.
    let period = milli.saturating_mul(20);
    let (mut fine, mut waited, mut quick) = (true, 0, u64::MAX);
    for n in 2u64..6 {
        // What the one before had is free when its period is over.
        let over = root.next(None, counter().saturating_add(period));
        fine = fine && refused(&over, Status::TimedOut);
        let given = ask(n);
        let dry = |root: &Root<'_, Noted<G>>| {
            let has = root.cell(SCHEDULER).map(|cell| cell.sched.consumed(&k));
            has.and_then(Result::ok).map_or(0, |has| has.emptied)
        };
        let before = dry(root);
        let turn = n != 2;
        if turn {
            fine = fine
                && shell.front(&k, Some(other), soon()).is_ok()
                && shell.front(&k, Some(it.badge), soon()) == Ok(false);
        }
        let paced = paced(root, bench, (milli / 4, period), levels::SHARED, &soon);
        let ended = it.way.end(&k, n, &soon);
        fine = fine && given == Ok(here) && ended == Ok(());
        let [rounds, missed, longest, odd, ..] = match paced {
            Ok(words) => words,
            Err(e) => {
                said.why(&e);
                fine = false;
                break;
            }
        };
        let line = Line::new().text("root front").hex(n).hex(missed);
        // And how often the scheduler's reserve ran dry meanwhile.
        let dry = dry(root).saturating_sub(before);
        line.hex(longest).text(" dry").hex(dry).say(k.gate);
        fine = fine && (rounds, odd) == (ROUNDS, 0);
        if turn {
            quick = quick.min(longest);
            // The servers are above it: one of the loader's longest
            // steps, some milliseconds in the software machine, comes
            // first.
            if quick < period {
                break;
            }
        } else {
            waited = longest;
        }
    }
    said.check(
        "quick-in-front-and-not-before",
        fine && quick < period && waited > period.saturating_mul(4),
    );
    root_slots.delete(&k, slot)?;
    root.slots.give_back(slot);
    Ok(())
}

/// Who is in front is said by a cell that has the right to it and to
/// nothing else, and beside this task, which always has work, only the
/// one it names is quick (scheduler's note §24): two cells that may have
/// a window work at a pace, half of it done by a server that both call.
/// The badges are those their manifests give them. First the name is
/// one that is gone, then the one, then the other. In the end the one's
/// asker gives its time to the other cell, as an app of two would.
fn chosen<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    bench: &Bench,
    (it, milli): (&Scheduler, u64),
    soon: impl Fn() -> u64,
) -> Result<bool, Error> {
    /// The cells: the server, the two that call it, who chooses.
    const SERVER: u64 = 21;
    const ONE: u64 = 22;
    const OTHER: u64 = 23;
    const CHOOSER: u64 = 24;
    const CELLS: [u64; 4] = [SERVER, ONE, OTHER, CHOOSER];
    /// How many rounds with each in front at most, and at least. In a slow
    /// software machine the calls of a round alone take longer than the small
    /// budget, but for one round in some twenty.
    const TRIES: u32 = 240;
    const LEAST: u32 = 4;
    let (k, here) = (root.k, root.own.core);
    let ask = Rights::WRITE.union(Rights::GRANT);
    let slice = milli.saturating_mul(4);
    let period = milli.saturating_mul(20);
    let mut numbers = Numbers::after(100);
    let mut number = || numbers.give().ok_or(Error::NoSlot);
    let window = Manifest {
        window: true,
        deadlines: 0,
        // One in front, which counts as two, and one that shares.
        most: 3,
    };
    let [gone, one, other] =
        [number()?, number()?, number()?].map(|number| Asks::of_cell(number, window).badge());
    let chooser = Asks::chooser(number()?).badge();
    // What only the check itself uses: ways to be deleted at the end.
    let mut mine = [None; 12];
    let mut free = mine.iter_mut();
    let mut way = |root: &mut Root<'_, Noted<G>>, of: SlotAddr, badge| {
        let (slot, at) = root.slots.take().ok_or(Error::NoSlot)?;
        *free.next().ok_or(Error::NoSlot)? = Some(slot);
        root.own.root.mint(&k, of, slot, ask, badge)?;
        Ok::<SlotAddr, Error>(at)
    };
    let scheduler = it.endpoint.slot();
    let quiet: Cap<Endpoint> = bench.memory.make(&k, &mut root.slots, 0)?;
    let serves: Cap<Endpoint> = bench.memory.make(&k, &mut root.slots, 0)?;

    // One that had a time in front and has ended.
    let ended = Way(Cap::at(way(root, scheduler, gone)?));
    let front = (1, Class::Front);
    let given = ended.time(&k, front, (slice, slice), Some(here), bench.time, soon());
    given.map_err(no_time)?;
    ended.end(&k, 1, &soon).map_err(no_time)?;

    // The time in front of the first, which its asker keeps a copy of.
    let (kept, kept_at) = root.slots.take().ok_or(Error::NoSlot)?;
    let mut app = None;
    for (cell, badge) in CELLS.into_iter().zip([0, one, other, 0]) {
        // The server's and the chooser's are the root task's.
        let (time, by) = if badge == 0 {
            ((cell, Class::Shared), it.way)
        } else {
            (front, Way(Cap::at(way(root, scheduler, badge)?)))
        };
        let given = by.time(&k, time, (slice, slice), Some(here), bench.time, soon());
        given.map_err(no_time)?;
        if cell == ONE {
            let change = Rights::READ.union(Rights::WRITE);
            root.own.root.copy(&k, bench.time, kept, change)?;
            app = Some(by);
        }
        let service = match cell {
            SERVER => (Given::Serves, 0, serves.slot(), Rights::READ),
            CHOOSER => (Given::Service, 6, way(root, scheduler, chooser)?, ask),
            _ => (Given::Service, 5, serves.slot(), ask),
        };
        let parent = way(root, root.endpoint.slot(), cell)?;
        let started = bench.start_with(root, cell, service, Cap::at(parent), &soon);
        started.map_err(not)?;
    }

    // Everybody but the server calls when it is ready for more, and with
    // each answer goes on.
    let own = root.own.thread;
    let round = |root: &mut Root<'_, Noted<G>>, name: Option<u64>| {
        let begin = counter().saturating_add(period.saturating_mul(2));
        let work = [milli / 16, period, 1, begin];
        let mut said = [[0u64; 2]; 3];
        let mut heard = root.next(None, soon());
        for n in 0..3 {
            // Who was answered already waits for its time with a call,
            // and is heard if another is late: it is to wait again.
            let late = soon();
            while matches!(&heard, Ok(Event::Called(m)) if m.label == 5) && counter() < late {
                heard = root.next(Some(&Message::empty(1)), late);
            }
            let Ok(Event::Called(m)) = heard else {
                return Err(Error::BadAnswer(1));
            };
            if m.label != if m.badge == CHOOSER { 6 } else { 7 } {
                return Err(Error::BadAnswer(4));
            }
            let place = m
                .badge
                .checked_sub(ONE)
                .and_then(|n| usize::try_from(n).ok());
            let [a, b, ..] = m.first;
            *place
                .and_then(|n| said.get_mut(n))
                .ok_or(Error::BadAnswer(2))? = [a, b];
            let words = if m.badge == CHOOSER {
                [name.unwrap_or(0), 0, 0, 0]
            } else {
                work
            };
            // In the end they are all let go: they are ended then.
            let answer = Message {
                label: 1,
                words: &words,
                caps: &[],
            };
            let until = if n == 2 {
                NO_WAIT.saturating_add(1)
            } else {
                soon()
            };
            heard = root.next(Some(&answer), until);
        }
        if !refused(&heard, Status::TimedOut) {
            return Err(Error::BadAnswer(3));
        }
        // One was so late that the round was not made ready in time: it
        // says nothing about anybody.
        let ready = counter() < begin.saturating_sub(period);
        // Let the name be said and a period go by, and then work without
        // a pause for long after the round is to begin, among those that
        // share.
        let nothing = Message::empty(0);
        let _ = ipc::call(&k, quiet, &nothing, begin.saturating_sub(period / 2));
        own.set_priority(&k, levels::SHARED, own)?;
        let end = begin.saturating_add(period.saturating_mul(3));
        while counter() < end {
            core::hint::spin_loop();
        }
        own.set_priority(&k, levels::ROOT, own)?;
        // Who is slow has rounds left: with this task away they are soon
        // done, and it hears nobody meanwhile.
        let rest = counter().saturating_add(period.saturating_mul(2));
        let _ = ipc::call(&k, quiet, &nothing, rest);
        Ok((said, ready))
    };
    let quick = |longest: u64| longest < period;
    let slow = |longest: u64| longest > period.saturating_mul(3) / 2;
    // What a round came to is said at the beginning of the next.
    let (_, mut ready) = round(root, Some(gone))?;
    let mut fine = true;
    let mut quicks = [0u32; 3];
    // How often one that was not in front was quick all the same, and in how
    // many rounds. A host that takes time away in the middle of a round can
    // do that once in many, and a level that somebody has who should not
    // does it in each round.
    let (mut strays, mut rounds) = (0u32, 0u32);
    // Each round alone, some of each: who is not in front is slow every
    // time. Who is in front is quick in one of three to all, and two
    // are waited for, since without the level there is none: with its
    // calls a round takes about the small budget in the software
    // machine, and when that is used it waits like the others.
    let enough = |quicks: u32, tries: u32| quicks >= 2 && tries >= LEAST;
    for tries in 0..TRIES {
        if quicks.iter().all(|n| enough(*n, tries)) {
            break;
        }
        for (n, name) in [(0usize, one), (1, other), (2, gone)] {
            let judged = ready;
            let (last, next) = round(root, Some(name))?;
            ready = next;
            if !judged {
                continue;
            }
            // Who was in front in the round before this one.
            let [[a, wrong], [b, odd], [done, refused]] = last;
            let line = Line::new().text("root chosen");
            let line = line.hex(u64::try_from(n).unwrap_or(9));
            line.hex(a).hex(b).say(k.gate);
            fine = fine && (wrong, odd, done, refused) == (0, 0, 1, 1);
            let (others, so) = match n {
                0 => (slow(a) && slow(b), true),
                1 => (slow(b), quick(a)),
                _ => (slow(a), quick(b)),
            };
            strays = strays.saturating_add(u32::from(!others));
            rounds = rounds.saturating_add(1);
            if let Some(quicks) = quicks.get_mut(n) {
                *quicks = quicks.saturating_add(u32::from(so));
            }
        }
    }

    // An app of two cells moves its time in front from one to the
    // other: the first is given an ordinary one, by which it loses that;
    // then the second is given it; and since the kernel ends a pair when
    // nobody has the first of it, the same words make it one again.
    let (asker, app) = (bench.loader.asker, app.ok_or(Error::NoSlot)?);
    let front_time: Cap<Sched> = Cap::at(kept_at);
    let shared = (2, Class::Shared);
    let given = app.time(&k, shared, (slice, slice), Some(here), bench.time, soon());
    given.map_err(no_time)?;
    asker
        .retime(&k, ONE, (Cap::at(bench.time), None), soon())
        .map_err(not)?;
    root.own.root.delete(&k, bench.time.index())?;
    asker
        .retime(&k, OTHER, (front_time, None), soon())
        .map_err(not)?;
    let alone = front_time.consumed(&k)?.pair;
    app.change(&k, 1, (slice, slice), soon()).map_err(no_time)?;
    let paired = front_time.consumed(&k)?.pair;
    fine = fine && alone.is_none() && paired == Some(Place::First);
    let (_, mut ready) = round(root, Some(one))?;
    let mut moved = 0u32;
    for tries in 0..TRIES {
        if enough(moved, tries) {
            break;
        }
        let judged = ready;
        let ([[a, wrong], [b, odd], _], next) = round(root, Some(one))?;
        ready = next;
        if !judged {
            continue;
        }
        let line = Line::new().text("root chosen, moved").hex(a).hex(b);
        line.say(k.gate);
        fine = fine && (wrong, odd) == (0, 0);
        strays = strays.saturating_add(u32::from(!slow(a)));
        rounds = rounds.saturating_add(1);
        moved = moved.saturating_add(u32::from(quick(b)));
    }
    let line = Line::new().text("root chosen strays");
    let line = line.hex(u64::from(strays)).text(" of");
    line.hex(u64::from(rounds)).say(k.gate);
    fine = fine && moved >= 2 && strays <= (rounds / 96).saturating_add(1);
    root.own.root.delete(&k, kept)?;
    root.slots.give_back(kept);

    for cell in CELLS {
        bench.loader.asker.end(&k, cell, &soon).map_err(not)?;
    }
    for slot in mine.into_iter().flatten() {
        root.own.root.delete(&k, slot)?;
        root.slots.give_back(slot);
    }
    for at in [quiet.slot(), serves.slot()] {
        root.own.root.delete(&k, at.index())?;
        root.slots.give_back(at.index());
    }
    Ok(fine && quicks.iter().all(|n| *n >= 2))
}

/// How often a check of a time is made at most, where the host of a
/// software machine can take time away in the middle of it. A processor
/// needs one, and `scripts/columen-cells-smoke.sh` holds a boot under KVM
/// to that.
const SLOW_TRIES: u32 = 3;

/// Three cells of one app and one of another, all of which always have
/// work, on one core: a half for each app, and not three quarters and
/// one (scheduler's note §25). What each ran is the kernel's own count.
///
/// Or, with `calls`, four apps with a cell each, of which the first calls
/// the loader in the way the probe knows by that number: a quarter for
/// each.
fn by_app<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    bench: &Bench,
    (it, milli, calls): (&Scheduler, u64, Option<u64>),
    soon: impl Fn() -> u64,
) -> Result<u64, Error> {
    /// The cells: the first is an app, the others are the other.
    const CELLS: [u64; 4] = [31, 32, 33, 34];
    let cheats = calls == Some(CHEATS);
    let (k, here) = (root.k, root.own.core);
    let ask = Rights::WRITE.union(Rights::GRANT);
    let slice = milli.saturating_mul(4);
    let mut numbers = Numbers::after(200);
    let mut app = |most| {
        let manifest = Manifest {
            window: false,
            deadlines: 0,
            most,
        };
        let number = numbers.give().ok_or(Error::NoSlot)?;
        Ok::<u64, Error>(Asks::of_cell(number, manifest).badge())
    };
    let many = app(3)?;
    let each = [app(2)?, app(1)?, app(1)?, app(1)?];
    let mut mine = [None; 14];
    let mut free = mine.iter_mut();
    let mut take = |root: &mut Root<'_, Noted<G>>| {
        let (slot, at) = root.slots.take().ok_or(Error::NoSlot)?;
        *free.next().ok_or(Error::NoSlot)? = Some(slot);
        Ok::<(u32, SlotAddr), Error>((slot, at))
    };
    let (mut times, mut ways) = ([None; 4], [None; 4]);
    let mut helpers = None;
    let nobody: Cap<Endpoint> = bench.memory.make(&k, &mut root.slots, 0)?;
    let (caller, caller_at) = take(root)?;
    let loader = bench.loader.endpoint.slot();
    root.own.root.mint(&k, loader, caller, ask, CALLER)?;
    let to = times.iter_mut().zip(&mut ways);
    for ((cell, alone), (time, its)) in CELLS.into_iter().zip(each).zip(to) {
        let first = cell == CELLS[0];
        let badge = if first || calls.is_some() {
            alone
        } else {
            many
        };
        let (way, way_at) = take(root)?;
        let scheduler = it.endpoint.slot();
        root.own.root.mint(&k, scheduler, way, ask, badge)?;
        let way = Way(Cap::at(way_at));
        *its = Some(way);
        let words = ((cell, Class::Shared), (slice, slice));
        let given = way.time(&k, words.0, words.1, Some(here), bench.time, soon());
        given.map_err(no_time)?;
        let (copy, copy_at) = take(root)?;
        root.own.root.copy(&k, bench.time, copy, Rights::READ)?;
        *time = Some(Cap::<Sched>::at(copy_at));
        let (parent, parent_at) = take(root)?;
        root.own
            .root
            .mint(&k, root.endpoint.slot(), parent, ask, cell)?;
        // A way it has no use for: that makes it the plain probe.
        let service = match calls {
            Some(_) if first && cheats => {
                // Its helper is a thread of the same app.
                let cell = root.cell(PESTERER).ok_or(Error::NoSlot)?;
                cell.thread.bind_sched(&k, Cap::at(bench.time))?;
                let to = root.cell(CHEATS).ok_or(Error::NoSlot)?.cnode;
                let to: Cap<CNode> = Cap::at(SlotAddr::root(to));
                let change = Rights::READ.union(Rights::WRITE);
                to.copy(&k, bench.time, ITS_TIME, change)?;
                root.own.root.delete(&k, bench.time.index())?;
                let words = ((CHEATS, Class::Shared), (slice, slice));
                let given = way.time(&k, words.0, words.1, Some(here), bench.time, soon());
                given.map_err(no_time)?;
                let (copy, copy_at) = take(root)?;
                root.own.root.copy(&k, bench.time, copy, Rights::READ)?;
                helpers = Some(Cap::<Sched>::at(copy_at));
                let cell = root.cell(CHEATS).ok_or(Error::NoSlot)?;
                cell.thread.bind_sched(&k, Cap::at(bench.time))?;
                root.own.root.delete(&k, bench.time.index())?;
                continue;
            }
            Some(how) if first => (Given::Service, how, caller_at, Rights::WRITE),
            _ => (Given::Service, 1, nobody.slot(), Rights::WRITE),
        };
        let started = bench.start_with(root, cell, service, Cap::at(parent_at), &soon);
        started.map_err(not)?;
    }
    // One that breaks its calls off waits by a call to here, which is
    // answered until the measuring begins.
    let next = |root: &mut Root<'_, Noted<G>>, answer: Option<&Message<'_>>, until| {
        let mut heard = root.next(answer, until);
        for _ in 0..1000 {
            match &heard {
                Ok(Event::Called(m)) if m.badge == CELLS[0] && m.label == WAITS => {
                    heard = root.next(Some(&Message::empty(STAY)), until);
                }
                _ => break,
            }
        }
        heard
    };
    let mut heard = next(root, None, soon());
    // The one that calls says nothing itself.
    let say = CELLS.len().saturating_sub(usize::from(calls.is_some()));
    for n in 1..=say {
        let said =
            matches!(&heard, Ok(Event::Called(m)) if m.label == 1 && CELLS.contains(&m.badge));
        if !said {
            return Err(Error::BadAnswer(1));
        }
        let until = if n == say {
            NO_WAIT.saturating_add(1)
        } else {
            soon()
        };
        heard = next(root, Some(&Message::empty(STAY)), until);
    }
    if !refused(&heard, Status::TimedOut) {
        return Err(Error::BadAnswer(2));
    }
    let ran = || {
        let mut ran = [0u64; 4];
        for (ran, time) in ran.iter_mut().zip(&times) {
            *ran = time.ok_or(Error::NoSlot)?.consumed(&k)?.ran;
        }
        let helped = match helpers {
            Some(time) => time.consumed(&k)?.ran,
            None => 0,
        };
        ran[0] = ran[0].saturating_add(helped);
        Ok::<([u64; 4], u64), Error>((ran, helped))
    };
    let nothing = Message::empty(0);
    let rest = |of: u64| {
        let until = counter().saturating_add(milli.saturating_mul(of));
        let _ = ipc::call(&k, nobody, &nothing, until);
    };
    // What the reserves of the two servers had that work for the caller.
    // (The scheduler works on its own as well.)
    let spent = |root: &Root<'_, Noted<G>>| {
        let of = |n| root.cell(n).and_then(|cell| cell.sched.consumed(&k).ok());
        let all = [MANAGER, LOADER].map(|n| of(n).map_or(0, |has| has.ran));
        all.iter().fold(0u64, |sum, n| sum.saturating_add(*n))
    };
    // Three looks, and then what they are worth.
    // The share of one that starts again all the time swings: it takes a
    // long look (scheduler's note §26).
    let (settle, look) = if cheats { (3200, 6400) } else { (400, 800) };
    rest(settle);
    let (spent_before, from) = (spent(root), counter());
    let (before, helped) = ran()?;
    rest(look);
    let (after, still) = ran()?;
    let long = counter().saturating_sub(from);
    let reserves = spent(root).saturating_sub(spent_before);
    let mut parts = [0u64; 4];
    for (parts, (after, before)) in parts.iter_mut().zip(after.iter().zip(before)) {
        *parts = after.saturating_sub(before);
    }
    let all: u64 = parts.iter().fold(0, |sum, part| sum.saturating_add(*part));
    let of = |part: u64| part.saturating_mul(1000).checked_div(all).unwrap_or(0);
    let line = match calls {
        Some(how) => Line::new().text("root by caller").hex(how).text(":"),
        None => Line::new().text("root by app"),
    };
    let line = line.hex(of(parts[0]));
    let line = line.hex(of(parts[1])).hex(of(parts[2])).hex(of(parts[3]));
    let line = line.text(" of 3e8");
    let state = ways[0].ok_or(Error::NoSlot)?.state(&k, here, soon());
    let untold = state.map_err(no_time)?.untold;
    let line = if calls.is_none() {
        line.text(" and untold").hex(untold)
    } else {
        line
    };
    line.say(k.gate);
    let line = Line::new().text("root by reserve").hex(reserves);
    line.text(" all").hex(all).say(k.gate);
    let line = Line::new().text("root by reserve in").hex(long);
    let line = line.text(" its helper").hex(still.saturating_sub(helped));
    line.say(k.gate);
    for (cell, way) in CELLS.into_iter().zip(ways) {
        if cheats && cell == CELLS[0] {
            root.take_down(PESTERER)?;
            root.take_down(CHEATS)?;
        } else {
            bench.loader.asker.end(&k, cell, &soon).map_err(not)?;
        }
        let way = way.ok_or(Error::NoSlot)?;
        way.end(&k, cell, &soon).map_err(no_time)?;
        if cheats && cell == CELLS[0] {
            way.end(&k, CHEATS, &soon).map_err(no_time)?;
        }
    }
    if calls.is_some() {
        Asker(Cap::at(caller_at)).end(&k, 1, &soon).map_err(not)?;
    }
    for slot in mine.into_iter().flatten() {
        // The copies of the times went with the times.
        match root.own.root.delete(&k, slot) {
            Ok(()) | Err(Error::Kernel(Status::EmptySlot)) => {}
            Err(e) => return Err(e),
        }
        root.slots.give_back(slot);
    }
    root.own.root.delete(&k, nobody.slot().index())?;
    root.slots.give_back(nobody.slot().index());
    // All else on the core, and most of it was theirs.
    let whole = all > milli.saturating_mul(600);
    // And a helper that stopped at an error would help nobody.
    let helped = !cheats || still > helped;
    if whole && helped {
        Ok(of(parts[0]))
    } else {
        Err(Error::BadAnswer(all))
    }
}

/// The number of the cell that helps the one below, and the way of
/// calling that is.
const CHEATS: u64 = 9;
/// The way of calling of one that breaks its calls off.
const CUTS_OFF: u64 = 12;
/// The same, call by call as it is let.
const CUTS_IN_TURN: u64 = 13;
/// What that one's call to here says.
const WAITS: u16 = 9;
/// The one that calls the loader without a pause, as its asker.
const CALLER: u64 = 78;
/// And of that one.
const PESTERER: u64 = 7;

/// Where that helper has the time of the other.
const ITS_TIME: u32 = 3;

/// A cell that calls the loader without a pause, as the asker `badge`,
/// and a second one that stops the first one's thread and starts it
/// again, over and over. Neither has a time yet: they are made before
/// the scheduler is there, which then is the only one to give any.
fn cheat<G: Gate>(root: &mut Root<'_, Noted<G>>, bench: &Bench, badge: u64) -> Result<(), Error> {
    const FIRST: u32 = 2;
    /// What the probe knows these services by.
    const STARTS_AGAIN: u64 = 9;
    const TIME: u64 = 10;
    const PESTERS_ON: u64 = 11;
    let k = root.k;
    let loader = bench.loader.endpoint;
    let ask = Rights::WRITE.union(Rights::GRANT);
    let own = root.pair((1 << 24, 1 << 25));
    fn plan(number: u64, given: &[(Given, u32, u64)], time: Time) -> Plan<'_> {
        Plan {
            number,
            image: &PROBE,
            memory_bits: 20,
            stack_bits: 14,
            slot_bits: 3,
            time,
            given,
        }
    }
    let time = || Time::Own(own.0, own.1);
    root.make_cell(PESTERER, 20, 3, |root, new| {
        let way = root.grants.give(&k, PESTERER, loader, ask)?;
        new.cnode.mint(&k, way.slot(), FIRST, ask, badge)?;
        let given = [(Given::Service, FIRST, PESTERS_ON)];
        root.fill(new, &plan(PESTERER, &given, time()))
    })?;
    let thread = root.cell(PESTERER).ok_or(Error::NoSlot)?.thread;
    root.make_cell(CHEATS, 20, 3, |root, new| {
        let change = Rights::READ.union(Rights::WRITE);
        // It goes with the memory of the cell whose thread it is.
        new.cnode.copy(&k, thread.slot(), FIRST, change)?;
        let given = [
            (Given::Service, FIRST, STARTS_AGAIN),
            (Given::Service, ITS_TIME, TIME),
        ];
        root.fill(new, &plan(CHEATS, &given, time()))
    })?;
    for number in [PESTERER, CHEATS] {
        let time = root.cell(number).ok_or(Error::NoSlot)?.sched;
        time.unbind(&k)?;
        root.give_time(time, (0, 0))?;
    }
    Ok(())
}

/// An error of the scheduler's client as one of the runtime's.
fn no_time(e: NoTime) -> Error {
    match e {
        NoTime::Call(e) => e,
        _ => Error::BadAnswer(0x71),
    }
}

/// Say what each server used of its reserve, and how often that ran
/// dry.
fn reserves<G: Gate>(root: &Root<'_, Noted<G>>) {
    let k = root.k;
    for number in [MANAGER, LOADER, SCHEDULER] {
        let has = root.cell(number).map(|cell| cell.sched.consumed(&k));
        if let Some(Ok(has)) = has {
            let line = Line::new().text("root reserve").hex(number).hex(has.ran);
            line.text(" dry").hex(has.emptied).say(k.gate);
        }
    }
}

/// The number of a cell that is begun and never runs.
const OTHER: u64 = LOADED + 1;
/// How many periods [`paced`] looks at.
const ROUNDS: u64 = 16;

/// The probe on the time in the bench's slot, with so much work in
/// every period, for [`ROUNDS`] of them, while this task works without a pause
/// at `level`, and below the deadlines calls the loader as well: what
/// the probe says of it.
fn paced<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    bench: &Bench,
    (work, period): (u64, u64),
    level: u8,
    soon: impl Fn() -> u64,
) -> Result<[u64; 6], Error> {
    let k = root.k;
    bench.start_on(root, false, &soon).map_err(not)?;
    let heard = root.next(None, soon());
    if !whole_probe(root, &heard, LOADED, 0b1110) {
        return Err(Error::BadAnswer(1));
    }
    let pace = Message {
        label: PACE,
        words: &[work, period, ROUNDS],
        caps: &[],
    };
    match root.next(Some(&pace), NO_WAIT.saturating_add(1)) {
        Err(Error::Kernel(Status::TimedOut)) => {}
        _ => return Err(Error::BadAnswer(2)),
    }
    // It is below the deadlines still, so the probe begins within this
    // period. Were it held up before that, it would begin after all the
    // work below, and wait for its periods while this task listens.
    // One that shares is let go first, for the same reason.
    let own = root.own.thread;
    if level < levels::ROOT {
        own.set_priority(&k, level, own)?;
        for _ in 0..4 {
            ipc::yield_now(&k);
        }
    }
    let begun = counter();
    while counter().saturating_sub(begun) < period {
        core::hint::spin_loop();
    }
    own.set_priority(&k, level, own)?;
    let mut busy = true;
    let end = counter().saturating_add(period.saturating_mul(ROUNDS.saturating_add(2)));
    while counter() < end {
        if level > levels::HIGHEST {
            continue;
        }
        // Some of the loader's longest steps, on this task's time.
        let asker = bench.loader.asker;
        let begun = asker.begin(&k, OTHER, &PROBE_FILE_NAMED, &NEW, soon());
        let filled = begun.and_then(|_| asker.file(&k, OTHER, PROBE_FILE, &soon));
        let ended = asker.end(&k, OTHER, &soon);
        busy = busy && filled.is_ok() && ended.is_ok();
    }
    own.set_priority(&k, levels::ROOT, own)?;
    let heard = root.next(None, soon());
    let said = match heard {
        Ok(Event::Called(m)) if m.badge == LOADED && m.label == 4 && m.words == 4 => Ok(m.first),
        Ok(Event::Called(m)) => Err(Error::BadAnswer(u64::from(m.label) << 8 | 3)),
        _ => Err(Error::BadAnswer(3)),
    };
    bench.loader.asker.end(&k, LOADED, &soon).map_err(not)?;
    if busy {
        said
    } else {
        Err(Error::BadAnswer(4))
    }
}

/// How many calls [`cut_in_turn`] looks at.
const CUTS: usize = 40;

/// What one call that was broken off came to, in counts: what the kernel
/// counts for the time of the one that made it beyond what that one says
/// it took, and what the reserves of the loader and the memory manager had.
type Cut = (u64, u64);

/// One that breaks its calls to the loader off, alone on the core, and
/// this task between any two of them: the first of five is one for which
/// the loader does nothing and that is let go to its end, the others begin
/// a cell and end it.
fn cut_in_turn<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    bench: &Bench,
    (it, milli): (&Scheduler, u64),
    soon: impl Fn() -> u64,
) -> Result<[Cut; CUTS], Error> {
    let (k, here) = (root.k, root.own.core);
    let ask = Rights::WRITE.union(Rights::GRANT);
    let slice = milli.saturating_mul(4);
    let take = |root: &mut Root<'_, Noted<G>>| root.slots.take().ok_or(Error::NoSlot);
    let nobody: Cap<Endpoint> = bench.memory.make(&k, &mut root.slots, 0)?;
    let (caller, parent, copy) = (take(root)?, take(root)?, take(root)?);
    let own = root.own.root;
    own.mint(&k, bench.loader.endpoint.slot(), caller.0, ask, CALLER)?;
    own.mint(&k, root.endpoint.slot(), parent.0, ask, LOADED)?;
    let (words, core) = ((LOADED, Class::Shared), Some(here));
    let given = it
        .way
        .time(&k, words, (slice, slice), core, bench.time, soon());
    given.map_err(no_time)?;
    own.copy(&k, bench.time, copy.0, Rights::READ)?;
    let service = (Given::Service, CUTS_IN_TURN, caller.1, Rights::WRITE);
    let started = bench.start_with(root, LOADED, service, Cap::at(parent.1), &soon);
    started.map_err(not)?;

    let time = Cap::<Sched>::at(copy.1);
    let look = |root: &Root<'_, Noted<G>>| {
        let mut spent = 0u64;
        for n in [MANAGER, LOADER] {
            let sched = root.cell(n).ok_or(Error::NoSlot)?.sched;
            spent = spent.saturating_add(sched.consumed(&k)?.ran);
        }
        Ok::<Cut, Error>((time.consumed(&k)?.ran, spent))
    };
    let rest = |of: u64| {
        let until = counter().saturating_add(milli.saturating_mul(of));
        let _ = ipc::call(&k, nobody, &Message::empty(0), until);
    };
    let waits = |heard: &Result<Event, Error>| matches!(heard, Ok(Event::Called(m)) if m.badge == LOADED && m.label == WAITS);
    let mut cuts = [(0, 0); CUTS];
    let mut heard = root.next(None, soon());
    for cut in &mut cuts {
        if !waits(&heard) {
            return Err(Error::BadAnswer(1));
        }
        // The reserves are whole again, and what was left is done.
        rest(40);
        let before = look(root)?;
        heard = root.next(Some(&Message::empty(STAY)), soon());
        // Less than a period: no more than one budget is owed for a call.
        rest(10);
        let after = look(root)?;
        let took = match &heard {
            Ok(Event::Called(m)) => m.first[0],
            _ => 0,
        };
        let charged = after.0.saturating_sub(before.0);
        let spent = after.1.saturating_sub(before.1);
        let line = Line::new().text("root cut").hex(charged);
        line.hex(took).hex(spent).say(k.gate);
        *cut = (charged.saturating_sub(took), spent);
    }
    bench.loader.asker.end(&k, LOADED, &soon).map_err(not)?;
    it.way.end(&k, LOADED, &soon).map_err(no_time)?;
    // What it left of a cell of its own.
    Asker(Cap::at(caller.1)).end(&k, 1, &soon).map_err(not)?;
    for slot in [caller.0, parent.0, copy.0, nobody.slot().index()] {
        // The copy of the time went with the time.
        match own.delete(&k, slot) {
            Ok(()) | Err(Error::Kernel(Status::EmptySlot)) => {}
            Err(e) => return Err(e),
        }
        root.slots.give_back(slot);
    }
    Ok(cuts)
}

/// Whether what the reserves had is charged to who broke the calls off.
/// The middle one of the calls for which they had nothing says what the
/// kernel counts besides. Of each other call it is
/// how much more than that the caller was charged, in parts of a hundred of
/// what the reserves had for it, and the middle one of these counts: what
/// else a machine does now and then is in a few calls and not in half of
/// them. That is nothing where the kernel doesn't charge it, and a whole
/// more where it does so twice (scheduler's note §27 has what was seen).
fn pays<G: Gate>(k: &Kernel<'_, G>, mut cuts: [Cut; CUTS]) -> bool {
    cuts.sort_unstable_by_key(|cut| (cut.1, cut.0));
    // Only those: what a call came to for which the reserves worked is no
    // measure for that.
    let (idle, rest) = cuts.split_at(cuts.partition_point(|cut| cut.1 == 0));
    let besides = idle.get(idle.len() / 2).map_or(0, |cut| cut.0);
    let mut parts = [0u64; CUTS];
    let mut count = 0usize;
    for (cut, part) in rest.iter().zip(&mut parts) {
        let more = cut.0.saturating_sub(besides).saturating_mul(100);
        *part = more.checked_div(cut.1).unwrap_or(0);
        count = count.saturating_add(1);
    }
    let parts = parts.get_mut(..count).unwrap_or(&mut []);
    parts.sort_unstable();
    let middle = parts.get(count / 2).copied().unwrap_or(0);
    let line = Line::new().text("root cut pays").hex(middle);
    let line = line
        .text(" of 64 in")
        .hex(u64::try_from(count).unwrap_or(0));
    let none = u64::try_from(idle.len()).unwrap_or(0);
    line.text(" and")
        .hex(none)
        .text(" beside")
        .hex(besides)
        .say(k.gate);
    idle.len() >= 3 && count >= 6 && (25..135).contains(&middle)
}

/// How many parts in 1000 of the next `counts` this core does not run
/// the root task, which does nothing but let others run. A `Yield`
/// that takes less than `short` came back to it at once: this image's
/// kernel says a line each time, which takes a tenth of a millisecond.
fn away<G: Gate>(k: &Kernel<'_, G>, counts: u64, short: u64) -> u64 {
    let begun = counter();
    let end = begun.saturating_add(counts);
    let mut away = 0u64;
    let mut last = begun;
    while last < end {
        ipc::yield_now(k);
        let now = counter();
        let took = now.saturating_sub(last);
        if took > short {
            away = away.saturating_add(took);
        }
        last = now;
    }
    let all = last.saturating_sub(begun);
    away.saturating_mul(1000).checked_div(all).unwrap_or(0)
}

/// A cell calls the loader over and over, as the asker `badge`, and its
/// time is taken away again and again, wherever the loader is just
/// then: that goes on with its reserve, and hears others. With a time,
/// the calls give that to the cell [`LOADED`], else they begin cells and
/// end them. How many calls were done, cut short and odd, and which
/// were done.
fn pestered<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    loader: &Loader,
    (badge, time): (u64, Option<Cap<Sched>>),
    soon: impl Fn() -> u64,
) -> Result<[u64; 4], Error> {
    const CELL: u64 = 7;
    const WAY: u32 = 2;
    const TIME: u32 = 3;
    /// What the probe calls the loader for, over and over.
    const PESTER: u64 = 2;
    /// How often its time is taken at most.
    const TURNS: u64 = 400;
    let k = root.k;
    let ask = Rights::WRITE.union(Rights::GRANT);
    root.make_cell(CELL, 20, 3, |root, new| {
        let way = root.grants.give(&k, CELL, loader.endpoint, ask)?;
        new.cnode.mint(&k, way.slot(), WAY, ask, badge)?;
        if let Some(time) = time {
            let change = Rights::READ.union(Rights::WRITE);
            let time = root.grants.give(&k, CELL, time, change)?;
            new.cnode.copy(&k, time.slot(), TIME, change)?;
        }
        let given = [
            (Given::Service, WAY, PESTER),
            (Given::Service, TIME, LOADED),
        ];
        let count = if time.is_some() { 2 } else { 1 };
        let plan = Plan {
            number: CELL,
            image: &PROBE,
            memory_bits: 20,
            stack_bits: 14,
            slot_bits: 3,
            time: root.own_time((1 << 24, 1 << 25)),
            given: given.get(..count).ok_or(Error::NoSlot)?,
        };
        root.fill(new, &plan)
    })?;
    let cell = *root.cell(CELL).ok_or(Error::NoSlot)?;
    let clock = root.clock;
    let mut said = None;
    for n in 0..TURNS {
        // Never the same moment, and now and then long enough for a
        // cell to be begun and ended.
        let more = n.saturating_mul(17_300_000).checked_rem(60_000_000);
        let wait = more.unwrap_or(0).saturating_add(1_000_000);
        let at = clock.and_then(|c| c.after(counter(), wait));
        match root.next(None, at.unwrap_or(FOREVER)) {
            Ok(Event::Called(m)) if m.badge == CELL && m.label == 3 => {
                said = Some(m.first);
                break;
            }
            Err(Error::Kernel(Status::TimedOut)) => {}
            Ok(_) => return Err(Error::BadAnswer(n)),
            Err(e) => return Err(e),
        }
        cell.sched.unbind(&k)?;
        // It is without any time, and the loader is there for others.
        // None of the root task's own cells failed by it.
        let (_, _, half) = loader.asker.state(&k, soon()).map_err(not)?;
        if half != 0 {
            return Err(Error::BadAnswer(half));
        }
        cell.thread.bind_sched(&k, cell.sched)?;
    }
    root.take_down(CELL)?;
    let [done, cut, odd, labels, ..] = said.unwrap_or([0; 6]);
    Line::new()
        .text("root cut short")
        .hex(cut)
        .text(" of")
        .hex(done.saturating_add(cut))
        .text(" and odd")
        .hex(odd)
        .text(" done")
        .hex(labels)
        .say(k.gate);
    Ok([done, cut, odd, labels])
}

/// Cells begun, filled and ended by an asker whose time is taken in the
/// middle: nothing is left over in the end. An error says what was not
/// so.
fn cut_short<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    loader: &Loader,
    soon: impl Fn() -> u64,
    none: impl Fn(&Kernel<'_, Noted<G>>) -> bool,
) -> Result<(), Error> {
    /// Its number as an asker of the loader's.
    const OTHER: u64 = 77;
    let k = root.k;
    let ask = Rights::WRITE.union(Rights::GRANT);
    let [done, cut, odd, labels] = pestered(root, loader, (OTHER, None), &soon)?;
    let (_, slot) = root.slots.take().ok_or(Error::NoSlot)?;
    let index = slot.index();
    root.own
        .root
        .mint(&k, loader.endpoint.slot(), index, ask, OTHER)?;
    let ended = Asker(Cap::at(slot)).end(&k, 1, &soon);
    root.own.root.delete(&k, index)?;
    root.slots.give_back(index);
    // To begin, to send a part and to end were each done.
    const ALL: u64 = 1 << BEGIN | 1 << FILE | 1 << END;
    if cut >= 16 && odd == 0 && done > cut && labels == ALL && ended == Ok(()) && none(&k) {
        Ok(())
    } else {
        Err(Error::BadAnswer(cut << 8 | odd))
    }
}

/// A cell that runs is given another time over and over, by calls whose
/// caller's time is taken in the middle: it runs all the while as far as
/// the loader knows, and in the end it has that time. An error says what
/// was not so.
fn retimed_short<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    bench: &Bench,
    soon: impl Fn() -> u64,
) -> Result<(), Error> {
    let k = root.k;
    let time: Cap<Sched> = root.memory.make(&k, &mut root.slots, 0)?;
    // A quarter of the core; what it starts with is a half.
    root.give_time(time, root.pair((1 << 20, 1 << 22)))?;
    bench.start(root, false, &soon).map_err(not)?;
    let heard = root.next(None, soon());
    let whole = whole_probe(root, &heard, LOADED, 0b1110);
    let stays = root.next(Some(&Message::empty(STAY)), NO_WAIT.saturating_add(1));
    let stays = refused(&stays, Status::TimedOut);
    let [_, cut, odd, labels] = pestered(root, &bench.loader, (ASKER, Some(time)), &soon)?;
    // The kernel's own count of that time is never more than a quarter,
    // and a whole one in one of three tries: a machine that does
    // something else meanwhile takes from it. On a processor nothing
    // does, and there the smoke script holds the boot to a whole one in
    // all three. What is seen from here
    // has that in it as well: it is only said here, and judged where
    // nothing was cut (`to_and_fro`).
    let (mut whole_quarter, mut over) = (false, false);
    for _ in 0..3 {
        let (began, before) = (counter(), time.consumed(&k)?);
        let seen = away(&k, root.nanos(1 << 27), root.nanos(1 << 19));
        let ran = time.consumed(&k)?.since(before);
        let all = counter().saturating_sub(began);
        let charged = ran.saturating_mul(1000).checked_div(all).unwrap_or(0);
        let line = Line::new().text("root away").hex(seen).hex(charged);
        line.text(" of 3e8").say(k.gate);
        whole_quarter = whole_quarter || (200..270).contains(&charged);
        over = over || charged >= 270;
    }
    // And by a caller that nobody disturbs. The loader's capability went
    // with the cell it came from, and the time is still the cell's: the
    // loader cannot take it away then, and says so.
    let asker = bench.loader.asker;
    let bound = Error::Kernel(Status::AlreadyMapped).word();
    let kept = asker.retime(&k, LOADED, (time, None), soon()) == Err(NoCell::Failed(bound));
    time.unbind(&k)?;
    let again = asker.retime(&k, LOADED, (time, None), soon());
    let state = asker.state(&k, soon());
    let ended = asker.end(&k, LOADED, &soon);
    root.own.root.revoke(&k, time.slot().index())?;
    root.own.root.delete(&k, time.slot().index())?;
    root.slots.give_back(time.slot().index());
    let fine = whole && stays && kept && labels == 1 << RETIME && again == Ok(());
    let there = matches!(state, Ok((1, _, 0))) && ended == Ok(());
    if fine && there && cut >= 16 && odd == 0 && whole_quarter && !over {
        Ok(())
    } else {
        Err(Error::BadAnswer(cut << 8 | odd))
    }
}

/// What a cell gets of the core whose time is changed to and fro
/// between a quarter of a short period and a quarter of one four times as
/// long: in 1000, as seen from here and as the kernel charged it. To
/// the long one as soon as a short one has begun, and
/// back when the long one's budget is used up.
fn to_and_fro<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    bench: &Bench,
    soon: impl Fn() -> u64,
) -> Result<(u64, u64), Error> {
    const SHORT: (u64, u64) = (1250, 5000);
    const LONG: (u64, u64) = (5000, 20_000);
    let k = root.k;
    let (short, long) = (root.counts(SHORT), root.counts(LONG));
    let milli = root.counts((1000, 0)).0;
    let time: Cap<Sched> = root.memory.make(&k, &mut root.slots, 0)?;
    root.give_time(time, short)?;
    let change = Rights::READ.union(Rights::WRITE);
    let cnode = root.own.root;
    cnode.copy(&k, time.slot(), bench.time.index(), change)?;
    bench.start_on(root, false, &soon).map_err(not)?;
    let heard = root.next(None, soon());
    let whole = whole_probe(root, &heard, LOADED, 0b1110);
    let stays = root.next(Some(&Message::empty(STAY)), NO_WAIT.saturating_add(1));
    let stays = refused(&stays, Status::TimedOut);
    let begun = counter();
    let end = begun.saturating_add(milli.saturating_mul(500));
    let before = time.consumed(&k)?;
    let (mut last, mut ran, mut away) = (begun, begun, 0u64);
    let mut is_long = false;
    while last < end {
        ipc::yield_now(&k);
        let now = counter();
        let took = now.saturating_sub(last);
        last = now;
        // Less is not the cell, whose budgets are longer.
        if took > milli.saturating_mul(3) / 4 {
            away = away.saturating_add(took);
            ran = now;
            if !is_long {
                root.give_time(time, long)?;
                is_long = true;
            }
        } else if is_long && now.saturating_sub(ran) > milli {
            root.give_time(time, short)?;
            is_long = false;
        }
    }
    let charged = time.consumed(&k)?.since(before);
    bench.loader.asker.end(&k, LOADED, &soon).map_err(not)?;
    let at = time.slot().index();
    cnode.revoke(&k, at)?;
    cnode.delete(&k, at)?;
    root.slots.give_back(at);
    let all = last.saturating_sub(begun);
    if !whole || !stays {
        return Err(Error::BadAnswer(LOADED));
    }
    let part = |counts: u64| counts.saturating_mul(1000).checked_div(all).unwrap_or(0);
    Ok((part(away), part(charged)))
}

/// The rest of what is offered, on objects made for it.
fn tour<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    said: &mut Said<'_, Noted<G>>,
    device: Option<Function>,
) -> Result<(), Error> {
    let k = root.k;
    let own = root.own;
    let block: Cap<Untyped> = root.grants.give_memory(&k, TOUR, &root.memory, TOUR_BITS)?;
    let memory = Untypeds::of(block, TOUR_BITS);
    let (parts, at) = root.slots.take().ok_or(Error::NoSlot)?;
    let bench: Cap<CNode> = memory.make_at(&k, at, 6)?;
    let mut slots: Slots = Slots::of_cnode(parts, 6).ok_or(Error::NoSlot)?;

    // Memory: written, then sealed; nothing writes it again.
    let frame: Cap<Frame> = memory.make(&k, &mut slots, 12)?;
    root.space
        .map(&k, &memory, &mut slots, frame, TOUR_AT, Access::Write, None)?;
    said.done("frame-unmap", frame.unmap(&k));
    said.done("frame-seal", frame.seal(&k));
    let written = frame.map(&k, root.space.cap(), TOUR_AT, Access::Write, None);
    said.check("sealed-is-not-written", refused(&written, Status::Sealed));

    // A table with nothing below it comes out, and then a mapping
    // there has no table.
    let mut other: Space = Space::new(memory.make(&k, &mut slots, 0)?);
    let space: Cap<SpaceKind> = other.cap();
    let top: Cap<PageTable> = memory.make(&k, &mut slots, 0)?;
    space.map_table(&k, top, 0, 1)?;
    said.done("table-unmap", remove(&k, || top.unmap(&k)));
    let lacks = frame.map(&k, space, TOUR_AT, Access::Read, None);
    said.check("no-table-no-map", refused(&lacks, Status::NotConfigured));
    said.done(
        "map-with-tables",
        other.map(&k, &memory, &mut slots, frame, TOUR_AT, Access::Read, None),
    );

    // Capabilities: a copy without the owner's right, one with it,
    // one with a badge, one moved; and what is derived ends with a
    // revoke of what it came from.
    let bell: Cap<Notification> = memory.make(&k, &mut slots, 0)?;
    let spare = |slots: &mut Slots| slots.take().ok_or(Error::NoSlot);
    let (owner, owner_at) = spare(&mut slots)?;
    let (badged, badged_at) = spare(&mut slots)?;
    let (moved, moved_at) = spare(&mut slots)?;
    let (plain, plain_at) = spare(&mut slots)?;
    said.done(
        "copy-owner",
        bench.copy_owner(&k, bell.slot(), owner, Rights::ALL),
    );
    said.done("mint", bench.mint(&k, owner_at, badged, Rights::WRITE, 5));
    let (_, again_at) = spare(&mut slots)?;
    let again = bench.mint(&k, badged_at, again_at.index(), Rights::WRITE, 6);
    said.check("no-second-badge", refused(&again, Status::NotBadgeable));
    said.done("move", bench.move_in(&k, badged_at, moved));
    said.done("copy", bench.copy(&k, bell.slot(), plain, Rights::ALL));
    let through: Cap<Notification> = Cap::at(moved_at);
    said.done("signal", ipc::signal(&k, through));
    said.check("wait", ipc::wait(&k, bell, NO_WAIT) == Ok(5));
    said.check(
        "wait-is-over",
        refused(&ipc::wait(&k, bell, NO_WAIT), Status::NotReady),
    );
    said.check(
        "a-copy-owns-nothing",
        refused(&bench.revoke(&k, plain), Status::NoRights),
    );
    said.done("revoke", remove(&k, || bench.revoke(&k, owner)));
    said.check(
        "revoked",
        refused(&ipc::signal(&k, through), Status::EmptySlot)
            && ipc::signal(&k, Cap::at(owner_at)) == Ok(()),
    );
    said.done("delete", remove(&k, || bench.delete(&k, plain)));
    said.check(
        "deleted",
        refused(
            &ipc::wait(&k, Cap::at(plain_at), NO_WAIT),
            Status::EmptySlot,
        ),
    );

    // Messages with nobody there.
    let endpoint: Cap<Endpoint> = memory.make(&k, &mut slots, 0)?;
    said.check(
        "send-to-nobody",
        refused(
            &ipc::send(&k, endpoint, &Message::empty(1)),
            Status::NotReady,
        ),
    );
    let reply: Cap<Reply> = memory.make(&k, &mut slots, 0)?;
    said.check(
        "reply-holds-nobody",
        reply.meeting(&k) == Ok(0) && reply.lost(&k) == Ok(0),
    );
    ipc::yield_now(&k);

    // A thread that never runs.
    let thread: Cap<Thread> = memory.make(&k, &mut slots, 0)?;
    let reserve: Cap<Sched> = memory.make(&k, &mut slots, 0)?;
    let cnode: Cap<CNode> = memory.make(&k, &mut slots, 1)?;
    said.done("thread-space", thread.set_space(&k, space));
    said.done("thread-root", thread.set_root(&k, cnode));
    said.done("thread-listens", thread.bind_notification(&k, Some(bell)));
    said.check(
        "reserve-needs-time",
        refused(&thread.set_reserve(&k, reserve), Status::NotConfigured),
    );
    let words = root.pair((1 << 20, 1 << 21));
    said.done(
        "thread-reserve",
        root.give_time(reserve, words)
            .and_then(|()| thread.set_reserve(&k, reserve)),
    );
    // It has all of that left.
    let consumed = reserve.consumed(&k);
    said.check(
        "nobody-ran-on-it",
        consumed.is_ok_and(|c| (c.ran, c.left, c.emptied) == (0, words.0, 0)),
    );
    // Its level goes with that time, and it sets its own up to the
    // most the time gives.
    let level = |to| {
        let control = root.control.as_ref().ok_or(Error::NoSlot)?;
        control.set_priority(&k, reserve, to)
    };
    said.check(
        "levels-up-to-the-most",
        level((3, 9)) == Ok(())
            && thread.set_priority(&k, 9, thread) == Ok(())
            && refused(&thread.set_priority(&k, 10, thread), Status::NoRights)
            && refused(&level((9, 3)), Status::BadArgument),
    );
    // Two times as a pair, for a share and what is over: neither can
    // be handed on by itself, and the pair ends as it was made.
    let share: Cap<Sched> = memory.make(&k, &mut slots, 0)?;
    let over: Cap<Sched> = memory.make(&k, &mut slots, 0)?;
    for sched in [share, over] {
        root.give_time(sched, words)?;
    }
    let second = |to| {
        let control = root.control.as_ref().ok_or(Error::NoSlot)?;
        control.set_second(&k, share, to)
    };
    let places = || -> Result<_, Error> { Ok([share.consumed(&k)?.pair, over.consumed(&k)?.pair]) };
    said.check(
        "a-second-time",
        refused(&second(Some(reserve)), Status::AlreadyMapped)
            && second(Some(over)) == Ok(())
            && refused(&thread.bind_sched(&k, over), Status::AlreadyMapped)
            && places() == Ok([Some(Place::First), Some(Place::Second)])
            && second(None) == Ok(())
            && places() == Ok([None, None]),
    );
    said.done(
        "time-has-a-number",
        root.control
            .as_ref()
            .ok_or(Error::NoSlot)
            .and_then(|control| control.set_number(&k, share, NUMBER)),
    );
    let mut image = [0u64; columen_rt::buffer::IMAGE];
    for (n, word) in image.iter_mut().enumerate().take(16) {
        *word = u64::try_from(n).unwrap_or(0).wrapping_add(0x100);
    }
    said.done("thread-registers", thread.write_registers(&k, &image));
    // Wipe the buffer, so that what is read is what the kernel wrote.
    if let Some(buffer) = k.buffer {
        buffer.put_image(&[0; columen_rt::buffer::IMAGE])?;
    }
    let read = thread.read_registers(&k);
    said.check(
        "thread-registers-read",
        read.is_ok_and(|r| r.get(..16) == image.get(..16)),
    );
    said.check(
        "thread-had-no-fault",
        thread.read_faults(&k)
            == Ok(Faults {
                count: 0,
                heard: false,
                called_by: 0,
                works_for: 0,
                answered: false,
            }),
    );

    let (_, bound_at) = spare(&mut slots)?;
    said.done("grant-bind", own.exec.bind(&k, space, bound_at));
    said.done(
        "interrupt-time",
        root.control
            .as_ref()
            .ok_or(Error::NoSlot)
            .and_then(|control| control.interrupt_time(&k, own.core)),
    );

    if let Some(group) = device.and_then(|d| d.group) {
        devices(root, said, (block, &memory, &mut slots), (group, bell))?;
    }
    Ok(())
}

/// The machine's I/O ports, of which a driver is given a few: the one
/// port here is the first serial line's for whatever a program likes to
/// keep in it, which nothing else reads.
fn ports<G: Gate>(
    root: &mut Root<'_, Noted<G>>,
    said: &mut Said<'_, Noted<G>>,
) -> Result<(), Error> {
    const SCRATCH: u16 = 0x3ff;
    let Some(every) = root.own.ports else {
        return Ok(());
    };
    let k = root.k;
    let (slot, at) = root.slots.take().ok_or(Error::NoSlot)?;
    let one = Ports::new(SCRATCH, 1).ok_or(Error::NoSlot)?;
    let both = Rights::READ.union(Rights::WRITE);
    let table = root.own.root;
    let minted = table.mint(&k, every.slot(), slot, both, one.raw());
    if said.done("port-range", minted).is_none() {
        return Ok(());
    }
    let range: Cap<IoPorts> = Cap::at(at);
    let mut kept = true;
    for byte in [0x5a, 0xa5] {
        range.write(&k, SCRATCH, Width::One, byte)?;
        kept &= range.read(&k, SCRATCH, Width::One)? == byte;
    }
    said.check("port-read-back", kept);
    said.check(
        "port-outside",
        refused(
            &range.read(&k, SCRATCH - 1, Width::One),
            Status::BadArgument,
        ) && refused(&range.read(&k, SCRATCH, Width::Two), Status::BadArgument),
    );
    remove(&k, || table.delete(&k, slot))
}

/// Domains, devices and interrupts, as far as they go without
/// driving a device: that is a driver's test.
fn devices<G: Gate>(
    root: &Root<'_, Noted<G>>,
    said: &mut Said<'_, Noted<G>>,
    (block, memory, slots): (Cap<Untyped>, &Untypeds, &mut Slots),
    (group, bell): (u16, Cap<Notification>),
) -> Result<(), Error> {
    let k = root.k;
    let own = root.own;
    let mut spare = || slots.take().map(|(_, at)| at).ok_or(Error::NoSlot);
    let (domain_at, device_at, handler_at) = (spare()?, spare()?, spare()?);
    let Some(domain): Option<Cap<DmaDomain>> = said.done(
        "domain-made",
        remove_or(&k, || own.iommu.make_domain(&k, block, domain_at)),
    ) else {
        return Ok(());
    };
    let Some(device) = said.done(
        "device-issued",
        own.iommu.issue_device(&k, group, device_at),
    ) else {
        return Ok(());
    };
    let table: Cap<PageTable> = memory.make(&k, slots, 0)?;
    said.done("domain-table", domain.map_table(&k, table, 0, 1));
    said.done("device-attached", domain.attach(&k, device));
    said.done("device-detached", remove(&k, || domain.detach(&k, device)));
    // Nobody drives it, so nothing of it was refused.
    said.done(
        "device-refused",
        device.refused(&k).and_then(|r| match r.count {
            0 => Ok(()),
            n => Err(Error::BadAnswer(u64::from(n))),
        }),
    );
    said.done("device-refused-address", device.refused_address(&k));
    let what = Handler {
        memory: block,
        device,
        first: 0,
        count: 1,
        core: own.core,
    };
    let handler = remove_or(&k, || own.irq.issue_handler(&k, what, handler_at));
    if let Some(handler) = said.done("handler-issued", handler) {
        said.done("handler-bell", handler.set_notification(&k, bell));
        said.done("handler-ack", handler.ack(&k));
    }
    Ok(())
}

/// Make a call again while the kernel asks for it.
fn remove_or<T, G: Gate>(
    k: &columen_rt::cap::Kernel<'_, G>,
    call: impl FnMut() -> Result<T, Error>,
) -> Result<T, Error> {
    columen_rt::again(columen_rt::memory::BUSY_TRIES, call, || ipc::yield_now(k))
}
