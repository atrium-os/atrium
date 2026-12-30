//! Worlds in which programs run freely (review finding C-FW).
//!
//! The other walks choose a call and look for somebody to make it.
//! Here three cores run programs, and what is called, and with what,
//! is what the program that runs on the core picks from its own state:
//! what is in the slots it can name, how far it has come in what it
//! does, whom it has yet to answer. Every call is a trap of the thread
//! that makes it. A program errs now and then: it names a slot that
//! is empty or none, a capability with too few rights, a kind that
//! does not fit.
//!
//! There are three programs that stay and one that comes and goes.
//! The maker has memory. It makes a cell from it (a root CNode, a
//! thread with its time, an endpoint to report faults at, memory of
//! its own and, half of the time, an address space of its own), sets
//! it running, and later takes the memory back with one revoke while
//! the cell runs on another core, and makes the next one there. The
//! server answers calls; it is also the cell's supervisor, and stops
//! it, starts it and reads its registers at any time. The client
//! calls with deadlines. The cell's thread does all of these and what
//! else its capabilities let it, faults, and makes system calls of
//! another kernel.
//!
//! In half of the worlds the threads have levels, and the server is a
//! scheduler too: it gives time its level and its most, links a second
//! budget to the cell's time or to its own and cuts the link again.
//! The cell sets its own level within its most, and time is lent from
//! one level to another by every call.
//!
//! Between any two entries into the kernel processors read memory,
//! interrupts arrive or are late, time passes and timers fire. The
//! model is beside the kernel at each step, and the sweep walks all
//! memory after each.

use super::*;

/// The slots of the world the programs know by what they are.
#[derive(Clone, Copy)]
struct Places {
    /// The maker's root CNode: its memory, the controls, the CNodes.
    maker: ObjId,
    /// The CNode maker and supervisor both reach: the cell's memory,
    /// its thread and its time, and the server's.
    shared: ObjId,
    /// The three threads that stay.
    threads: [ObjId; 3],
    /// What the server has as a scheduler, in a world with levels: the
    /// SchedControl, time to link as a second, and the client's time.
    schedules: Option<[SlotRef; 3]>,
}

impl Places {
    const fn of(self, index: u16) -> SlotRef {
        SlotRef {
            cnode: self.maker,
            index,
        }
    }
    const fn control(self) -> SlotRef {
        self.of(1)
    }
    const fn grant(self) -> SlotRef {
        self.of(2)
    }
    /// Where the CNode with the cell's address space goes.
    const fn tables(self) -> SlotRef {
        self.of(4)
    }
    /// Where the cell's root CNode goes.
    const fn root(self) -> SlotRef {
        self.of(5)
    }
    const fn stubs(self) -> SlotRef {
        self.of(6)
    }
    const fn at(self, index: u16) -> SlotRef {
        SlotRef {
            cnode: self.shared,
            index,
        }
    }
    /// The untyped memory a cell is made from.
    const fn chunk(self) -> SlotRef {
        self.at(0)
    }
    const fn thread(self) -> SlotRef {
        self.at(1)
    }
    const fn time(self) -> SlotRef {
        self.at(2)
    }
    const fn endpoint(self) -> SlotRef {
        self.at(3)
    }
    /// The server's thread and its time.
    const fn server(self) -> SlotRef {
        self.at(5)
    }
    const fn servers_time(self) -> SlotRef {
        self.at(6)
    }
}

/// How far the maker is with the cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// The next step of the making, by its number.
    Making(usize),
    /// The cell runs, for so many more turns of the maker.
    Running(usize),
    /// The cell is taken down, in this way.
    Ending(usize),
}

/// What happened that the walk is for.
#[derive(Default, Debug)]
struct Free {
    steps: u64,
    /// Steps with no thread on any core.
    empty: u64,
    calls: u64,
    slips: u64,
    /// Cells set running, and those taken down to the last object.
    begun: u64,
    ended: u64,
    /// Those of them whose thread a core ran, or whose space a core
    /// had loaded, as the revoke that ends them began.
    ended_running: u64,
    /// Whose thread waited in a call of its own.
    ended_waiting: u64,
    /// And whose time was lent over a call as it began.
    ended_lent: u64,
    /// Steps with time lent to a server.
    lent: u64,
    /// The steps of ending that came back unfinished.
    unfinished: u64,
    faults: u64,
    foreign: u64,
    touches: u64,
    fired: u64,
    /// Stops, starts and register calls on the cell's thread as
    /// another core ran it.
    meddled: u64,
    /// Worlds with levels: the scheduler's calls that were done, by
    /// what they do: a level by the control, one within a most, a
    /// link, a cut.
    ranked: [u64; 4],
    /// Calls with anything the thread could name, and those done.
    any: [u64; 2],
    /// Steps with a pair linked, and those of them in which its
    /// second was the one in use; with time lent to a thread of
    /// another level; with a pair's time lent.
    paired: u64,
    turned: u64,
    lent_across: u64,
    lent_pair: u64,
    /// Steps with time lent over two calls or more, and with a thread
    /// that owes a turn of its level.
    deep: u64,
    owing: u64,
    /// Steps with two and with three cores in threads.
    together: [u64; 2],
    /// Worlds that ended early, their maker lost.
    lost: u64,
    methods: usize,
    /// The steps of making that were done, and that were refused.
    made: std::collections::BTreeMap<usize, (u64, u64)>,
    refused: std::collections::BTreeMap<String, u64>,
}

fn there(w: &World, s: SlotRef) -> Option<columen_model::Cap> {
    w.model.slot_view(s).ok().and_then(|v| v.cap)
}

fn make(untyped: SlotRef, kind: Kind, bits: u8, dst: SlotRef) -> Op {
    Op::Retype {
        untyped,
        kind,
        bits,
        dsts: vec![dst],
    }
}

/// The world with the three programs that stay, their cores taking
/// threads from queues.
fn free_world(seed: u64) -> (Box<World>, Places) {
    let booted = World::boot_whole(BIG_BITS, true, true, 0, true, true, false);
    let mut w = Box::new(booted);
    w.ipc = true;
    let u = S::BOOT_UNTYPED_SLOT;
    let whole = Rights::ALL;
    let empty: Vec<SlotRef> = (0..CN as u16)
        .map(root)
        .filter(|s| there(&w, *s).is_none())
        .collect();
    let does = |w: &mut World, op: Op| assert_eq!(w.apply(&op), Ok(true), "{op:?}");
    // Two CNodes no program reaches hold what the world stands on.
    does(&mut w, make(u, Kind::CNode, 0, empty[0]));
    let keep = object(&w, empty[0]);
    for i in 0..4 {
        does(&mut w, make(u, Kind::CNode, 0, slot(keep, i)));
    }
    let [maker, shared, peers, more] = [0, 1, 2, 3].map(|i| object(&w, slot(keep, i)));
    for i in 0..4 {
        does(&mut w, make(u, Kind::PageTable, 0, slot(more, i)));
    }
    let space = slot(keep, 4);
    does(&mut w, make(u, Kind::AddressSpace, 0, space));
    let mut place = TableAt::Top;
    for i in 0..4 {
        does(&mut w, Op::MapTable(slot(more, i), space, place));
        place = if i == 0 {
            TableAt::Lower
        } else {
            TableAt::Under(object(&w, slot(more, i)))
        };
    }
    let leaf = object(&w, slot(more, 3));
    let (stubs, ticket) = (slot(more, 4), slot(more, 5));
    for op in [
        make(u, Kind::Frame, 0, stubs),
        Op::Seal(stubs),
        Op::Endorse(stubs, S::exec_grant_slot(), ticket),
        Op::Map(stubs, space, leaf, Access::Exec, Some(ticket)),
        Op::SetTrapPage(space, stubs, true),
    ] {
        does(&mut w, op);
    }
    let p = Places {
        maker,
        shared,
        threads: [ObjId(0); 3],
        schedules: (seed / 2 % 2 == 1).then_some([5, 6, 3].map(|i| slot(peers, i))),
    };
    // What the maker has.
    for op in [
        Op::Copy(S::sched_control_slot(), p.control(), whole),
        Op::Copy(S::exec_grant_slot(), p.grant(), whole),
        Op::CopyOwner(slot(keep, 1), p.of(3), whole),
        Op::Copy(stubs, p.stubs(), whole),
        make(u, Kind::Endpoint, 0, p.endpoint()),
        Op::Copy(space, p.at(4), whole),
        // What server and client have: the endpoint, a Reply object,
        // a notification, a frame, and all the maker shares.
        Op::Mint(p.endpoint(), slot(peers, 0), whole, 7),
        make(u, Kind::Reply, 0, slot(peers, 1)),
        make(u, Kind::Notification, 0, slot(peers, 2)),
        make(u, Kind::Frame, 0, slot(peers, 3)),
        Op::CopyOwner(slot(keep, 1), slot(peers, 4), whole),
        Op::Map(slot(peers, 3), space, leaf, Access::Write, None),
    ] {
        does(&mut w, op);
    }
    // The threads and their time, in slots nobody else has.
    let last = empty.get(1).copied().unwrap_or(slot(keep, 5));
    does(&mut w, make(u, Kind::CNode, 0, last));
    let run = object(&w, last);
    let mut threads = [ObjId(0); 3];
    for (k, known) in threads.iter_mut().enumerate() {
        let i = 2 * k as u16;
        let (thread, time) = (slot(run, i), slot(run, i + 1));
        does(&mut w, make(u, Kind::Thread, 0, thread));
        does(&mut w, make(u, Kind::SchedContext, 0, time));
        *known = object(&w, thread);
        let root = slot(keep, if k == 0 { 0 } else { 2 });
        does(&mut w, Op::SetSpace(thread, space));
        does(&mut w, Op::SetRoot(thread, root, 1000));
        does(&mut w, Op::SetBuffer(thread, slot(peers, 3)));
        let core = if seed % 4 == 0 { 0 } else { k as u8 };
        let control = S::sched_control_slot();
        // Endless time in a third of the worlds, in the rest small
        // budgets that are run out and filled again.
        if seed % 3 == 0 {
            w.cored_mut().on = Some(core);
            does(&mut w, Op::Configure(control, time, true));
        } else {
            let period = if seed % 3 == 1 { 30 } else { 9 };
            // Some have a budget as long as its period, which is a
            // slice: whoever has used one up is behind its equals.
            let slice = p.schedules.is_some() && seed % 5 < 3;
            let budget = if slice { period } else { period / 2 };
            does(
                &mut w,
                Op::ConfigureBudget(control, time, budget, period, core),
            );
        }
        // In some worlds the server has its time as a reserve, and so
        // serves on its callers'.
        if k == 1 && p.schedules.is_some() && seed % 16 >= 6 {
            does(&mut w, Op::SetReserve(thread, Some(time)));
        } else {
            does(&mut w, Op::BindSched(thread, time));
        }
        if k == 1 {
            does(&mut w, Op::Copy(thread, p.server(), whole));
            does(&mut w, Op::Copy(time, p.servers_time(), whole));
        }
        // The maker's level is above most of them, or it would seldom
        // have a turn.
        if p.schedules.is_some() {
            let level = [4, 2, 1 + (seed / 4 % 4) as u8][k];
            does(&mut w, Op::SetSchedPriority(control, time, level, 5));
        }
        does(&mut w, Op::Resume(thread));
    }
    if let Some([control, spare, clients]) = p.schedules {
        does(&mut w, Op::Copy(S::sched_control_slot(), control, whole));
        does(&mut w, make(u, Kind::SchedContext, 0, spare));
        // The buffer's frame makes room for it.
        does(&mut w, Op::Move(clients, slot(run, 6)));
        does(&mut w, Op::Copy(slot(run, 5), clients, whole));
    }
    does(
        &mut w,
        make(S::memory_untyped_slot_of(0), Kind::Untyped, 16, p.chunk()),
    );
    w.cored_mut().traps = true;
    w.cored_mut().serve_first = seed % 2 == 0;
    w.keep_queues();
    (w, Places { threads, ..p })
}

/// The steps of making a cell, in order; `None` where this cell has
/// no such step, and `Err` when it is made.
fn making(
    w: &World,
    rng: &mut Rng,
    p: Places,
    n: usize,
    own_space: bool,
) -> Result<Option<Op>, ()> {
    let u = p.chunk();
    let whole = Rights::ALL;
    let within = |cnode: SlotRef, index: u16| there(w, cnode).map(|c| slot(c.obj, index));
    let root = |index| within(p.root(), index);
    let table = |index| within(p.tables(), index);
    // Where the frame the cell writes is mapped: in its own space by
    // its own last table, or in the others' by theirs.
    let in_space = if own_space { table(0) } else { Some(p.at(4)) };
    let op = match n {
        1 => Some(make(u, Kind::CNode, 0, p.root())),
        2 if own_space => Some(make(u, Kind::CNode, 0, p.tables())),
        3 if own_space => table(0).map(|s| make(u, Kind::AddressSpace, 0, s)),
        4..=7 if own_space => table(n as u16 - 3).map(|s| make(u, Kind::PageTable, 0, s)),
        8..=11 if own_space => table(0).zip(table(n as u16 - 7)).map(|(space, t)| {
            let at = match n {
                8 => TableAt::Top,
                9 => TableAt::Lower,
                _ => there(w, slot(t.cnode, t.index - 1))
                    .map_or(TableAt::Lower, |c| TableAt::Under(c.obj)),
            };
            Op::MapTable(t, space, at)
        }),
        12 if own_space => table(5).map(|s| Op::Endorse(p.stubs(), p.grant(), s)),
        // The stubs are mapped through a capability of their own.
        13 if own_space => root(5).map(|s| Op::Copy(p.stubs(), s, whole)),
        14 if own_space => match (
            root(5),
            table(0),
            table(4).and_then(|t| there(w, t)),
            table(5),
        ) {
            (Some(f), Some(space), Some(leaf), Some(ticket)) => {
                Some(Op::Map(f, space, leaf.obj, Access::Exec, Some(ticket)))
            }
            _ => None,
        },
        15 if own_space => root(5)
            .zip(table(0))
            .map(|(f, space)| Op::SetTrapPage(space, f, rng.chance(70))),
        16 => Some(make(u, Kind::Thread, 0, p.thread())),
        17 => Some(make(u, Kind::SchedContext, 0, p.time())),
        18 => root(0).map(|s| Op::Mint(p.endpoint(), s, whole, 9)),
        19 => root(1).map(|s| make(u, Kind::Reply, 0, s)),
        20 => root(2).map(|s| make(u, Kind::Frame, 0, s)),
        21 => root(3).map(|s| make(u, Kind::Notification, 0, s)),
        22 => root(4).map(|s| make(u, Kind::Untyped, 12, s)),
        23 => root(6).map(|s| Op::Copy(p.thread(), s, whole)),
        24 => root(2).zip(in_space).and_then(|(f, space)| {
            let of = there(w, space)?.obj;
            let under = w
                .slots_where(|c| c.is_some_and(|c| c.kind == Kind::PageTable))
                .into_iter()
                .map(|s| object(w, s))
                .find(|t| w.path(*t).is_some_and(|(s, way)| s == of && way.len() == 3))?;
            Some(Op::Map(f, space, under, Access::Write, None))
        }),
        25 => root(2).map(|f| Op::SetBuffer(p.thread(), f)),
        26 => Some(Op::SetRoot(p.thread(), p.root(), TRAP_STEPS)),
        27 => in_space.map(|s| Op::SetSpace(p.thread(), s)),
        28 if rng.chance(70) => Some(Op::SetFaultEndpoint(p.thread(), root(0), TRAP_STEPS)),
        29 => Some(Op::ConfigureBudget(
            p.control(),
            p.time(),
            [9, 20, 29][rng.below(3)],
            30,
            rng.below(CORES) as u8,
        )),
        // As its reserve, half of the time where there are levels: from
        // its first receive on it is a server on the time of others.
        30 if p.schedules.is_some() && rng.chance(50) => {
            Some(Op::SetReserve(p.thread(), Some(p.time())))
        }
        30 => Some(Op::BindSched(p.thread(), p.time())),
        31 => Some(Op::Resume(p.thread())),
        0..=31 => None,
        _ => return Err(()),
    };
    Ok(op)
}

/// A call that is somebody's slip: any method, on anything the thread
/// can name; or a message call at any address at all.
fn slip(w: &World, rng: &mut Rng) -> Op {
    let any = |rng: &mut Rng| A {
        via: rng.chance(25).then(|| rng.below(CN) as u16),
        index: rng.below(CN) as u16,
    };
    match rng.below(10) {
        0 => Op::CallUntil(any(rng), w.kernel.now() + 4),
        1 => Op::RecvUntil(any(rng), any(rng), w.kernel.now() + 4),
        2 => Op::SendAt(any(rng)),
        3 => Op::SignalAt(any(rng)),
        4 => Op::WaitUntil(any(rng), w.kernel.now() + 4),
        5 | 6 => core_op(w, rng),
        _ => method_op(w, rng, true),
    }
}

/// Any method with anything the thread can name, whatever kind it is
/// of, and any number: picked from no list of what makes sense. What
/// is no method, no address or no header at all is the raw traps'
/// matter, which go before many of the calls here (`World::probe`).
fn anything(w: &World, rng: &mut Rng, me: ObjId) -> Option<Op> {
    let root = w.model.thread_root(me)?;
    let ways = std::iter::once(None).chain((0..CN as u16).map(Some));
    let every = ways.flat_map(|via| (0..CN as u16).map(move |index| A { via, index }));
    let named: Vec<SlotRef> = every
        .filter_map(|a| w.model.resolve(root, a, columen_model::Reach::Use).ok())
        .collect();
    let full: Vec<SlotRef> = named
        .iter()
        .copied()
        .filter(|s| there(w, *s).is_some())
        .collect();
    let method = rng.below(39);
    // On something of the kind it is for, or the trap says so before
    // anything else; what it takes is of any kind.
    let kind = match method {
        0..=10 => Kind::Thread,
        11..=13 => Kind::SchedContext,
        14..=18 => Kind::SchedControl,
        19..=21 => Kind::Frame,
        22 => Kind::PageTable,
        23 | 24 => Kind::AddressSpace,
        25 | 26 => Kind::ExecGrant,
        27 | 28 => Kind::Untyped,
        29 | 30 => Kind::Reply,
        _ => Kind::CNode,
    };
    let of: Vec<SlotRef> = full
        .iter()
        .copied()
        .filter(|s| there(w, *s).is_some_and(|c| c.kind == kind))
        .collect();
    let on = if kind == Kind::CNode {
        named[rng.below(named.len())]
    } else {
        rng.pick(&of)?
    };
    let s = |rng: &mut Rng| full[rng.below(full.len())];
    let to = |rng: &mut Rng| named[rng.below(named.len())];
    let number = |rng: &mut Rng| match rng.below(4) {
        0 => rng.next(),
        1 => 1 << rng.below(64),
        _ => rng.below(40) as u64,
    };
    // The model does not know how many cores there are: a core there is
    // not is the kernel's own tests' matter.
    let small = |rng: &mut Rng| number(rng) as u8;
    let or_none = |rng: &mut Rng| rng.chance(70).then(|| s(rng));
    let any_kind = |rng: &mut Rng| {
        let there = there(w, s(rng));
        there.map_or(Kind::Frame, |c| c.kind)
    };
    let a = s(rng);
    Some(match method {
        0 => Op::Resume(on),
        1 => Op::Suspend(on),
        2 => Op::SetSpace(on, a),
        3 => Op::SetBuffer(on, a),
        4 => Op::BindNotification(on, or_none(rng)),
        5 => Op::BindSched(on, a),
        6 => Op::SetReserve(on, Some(a)),
        7 => Op::SetPriority(on, small(rng), a),
        8 => Op::SetRoot(on, a, TRAP_STEPS),
        9 => Op::SetFaultEndpoint(on, or_none(rng), TRAP_STEPS),
        10 => Op::ReadRegisters(on),
        11 | 12 => Op::UnbindSched(on),
        13 => Op::Consumed(on),
        14 => Op::ConfigureBudget(on, a, number(rng), number(rng), rng.below(CORES) as u8),
        15 => Op::SetSecond(on, a, or_none(rng)),
        16 => Op::SetNumber(on, a, number(rng)),
        17 => Op::SetSchedPriority(on, a, small(rng), small(rng)),
        18 => Op::Ask(Asked::Interrupts(rng.below(CORES) as u8), on),
        19 => Op::Unmap(on),
        20 => Op::Seal(on),
        21 => {
            let access = [Access::Read, Access::Write, Access::Exec][rng.below(3)];
            let under = there(w, s(rng)).map_or(ObjId(0), |c| c.obj);
            Op::Map(on, a, under, access, or_none(rng))
        }
        22 => Op::UnmapTable(on),
        23 => Op::SetTrapPage(on, a, rng.chance(50)),
        24 => {
            let under = there(w, s(rng)).map_or(ObjId(0), |c| c.obj);
            let at = [TableAt::Top, TableAt::Lower, TableAt::Under(under)][rng.below(3)];
            Op::MapTable(a, on, at)
        }
        25 => Op::Bind(on, a, to(rng)),
        26 => Op::Endorse(a, on, to(rng)),
        27 | 28 => make(on, any_kind(rng), rng.below(18) as u8, to(rng)),
        29 => Op::Ask(Asked::Meeting, on),
        30 => Op::Ask(Asked::Lost, on),
        31 | 32 => Op::Copy(a, on, any_rights(rng)),
        33 => Op::CopyOwner(a, on, any_rights(rng)),
        34 => Op::Mint(a, on, any_rights(rng), number(rng)),
        35 | 36 => Op::Move(a, on),
        // Seldom, or the threads that stay soon have nothing left.
        37 if rng.chance(30) => Op::Revoke(on, TRAP_STEPS),
        _ => Op::Delete(on, TRAP_STEPS),
    })
}

/// Whether the thread that runs can make the call by a trap.
fn can_make(w: &World, op: &Op) -> bool {
    matches!(
        op,
        Op::CallUntil(..)
            | Op::RecvUntil(..)
            | Op::ReplyRecv(..)
            | Op::SendAt(..)
            | Op::SignalAt(..)
            | Op::WaitUntil(..)
    ) || w.as_a_trap(op).is_some()
        || w.method_trap(op).is_some()
}

/// What a program that calls and answers does next, from its root
/// CNode: slot 0 an endpoint, 1 a Reply object, 2 or 3 a notification.
fn speaks(w: &World, rng: &mut Rng, me: ObjId, bell: u16, serves: bool) -> Op {
    let near = |index| A { via: None, index };
    let soon = w.kernel.now() + [0, 3, 8, 20][rng.below(4)];
    let soon = if rng.chance(5) { u64::MAX } else { soon };
    let reply = w.model.thread_root(me).and_then(|r| there(w, slot(r, 1)));
    let owes = reply.is_some_and(|c| c.kind == Kind::Reply && w.model.held_by(c.obj).is_some());
    // On the time of whoever it owes an answer it asks another first.
    if owes && serves && rng.chance(45) {
        return Op::CallUntil(near(0), soon.saturating_add(25));
    }
    match rng.below(10) {
        0 => Op::SignalAt(near(bell)),
        1 => Op::WaitUntil(near(bell), soon),
        2 => Op::SendAt(near(0)),
        _ if owes => Op::ReplyRecv(near(1), near(0), soon, None),
        _ if serves == rng.chance(90) => Op::RecvUntil(near(0), near(1), soon),
        _ => Op::CallUntil(near(0), soon),
    }
}

/// What the supervisor does to the cell's thread, whatever it is
/// about on whichever core.
fn meddles(w: &World, rng: &mut Rng, p: Places) -> Op {
    let t = p.thread();
    let stopped = there(w, t)
        .and_then(|c| w.model.obj_view(c.obj).ok())
        .is_some_and(|o| !o.started);
    match rng.below(40) {
        _ if stopped && rng.chance(60) => Op::Resume(t),
        0..=9 => Op::Suspend(t),
        10..=15 => Op::Resume(t),
        16..=21 => Op::ReadRegisters(t),
        22..=24 => Op::ReadFaults(t),
        25 | 26 => Op::UnbindSched(p.time()),
        27..=38 => Op::BindSched(t, p.time()),
        _ => Op::Delete(t, TRAP_STEPS),
    }
}

/// What the server does as a scheduler: levels for the cell's time, the
/// client's and its own, and a second budget for one of them. A second has to be
/// of the first's core, and to have time.
fn schedules(w: &World, rng: &mut Rng, p: Places, has: [SlotRef; 3]) -> Op {
    let [control, spare, clients] = has;
    let first = [p.time(), p.servers_time(), clients, clients][rng.below(4)];
    let level = rng.below(5) as u8;
    let sched = |s| there(w, s).map(|c| c.obj);
    let core = sched(first).and_then(|s| w.model.sched_core(s));
    let pair = sched(spare).and_then(|s| w.model.second_of(s));
    let linked = pair.is_some();
    // Cut while the second is the one in use, the first most often
    // used up.
    if let Some((of, _, true)) = pair.filter(|_| rng.chance(12)) {
        let all = [p.time(), p.servers_time(), clients];
        let named = all.into_iter().find(|s| sched(*s) == Some(of));
        if let Some(first) = named {
            return Op::SetSecond(control, first, None);
        }
    }
    let of = sched(spare).and_then(|s| w.model.sched_core(s));
    match rng.below(10) {
        0..=2 => Op::SetSchedPriority(control, first, level, level + rng.below(3) as u8),
        3 | 4 => {
            let thread = [p.thread(), p.server()][rng.below(2)];
            let by = [p.thread(), p.server()][rng.below(2)];
            Op::SetPriority(thread, level, by)
        }
        5 if linked => Op::SetSecond(control, first, None),
        6 if linked => Op::SetPriority(p.thread(), level, p.server()),
        _ if core != of || rng.chance(20) => Op::ConfigureBudget(
            control,
            spare,
            [2, 5, 15][rng.below(3)],
            15,
            core.unwrap_or(0),
        ),
        _ => Op::SetSecond(control, first, Some(spare)),
    }
}

/// What the cell's program does with what it was given.
fn cell(w: &World, rng: &mut Rng, me: ObjId) -> Op {
    let Some(root) = w.model.thread_root(me) else {
        return slip(w, rng);
    };
    let at = |index| slot(root, index);
    match rng.below(26) {
        // Its own level, on its own authority.
        9 if rng.chance(60) => Op::SetPriority(at(6), rng.below(6) as u8, at(6)),
        0 | 1 | 20 | 21 => {
            let kind = [Kind::Frame, Kind::Endpoint, Kind::Notification, Kind::Reply];
            make(at(4), kind[rng.below(4)], 0, at([5, 6][rng.below(2)]))
        }
        2 | 3 | 22 => Op::Delete(at([5, 6][rng.below(2)]), TRAP_STEPS),
        4 => Op::Revoke(at(4), TRAP_STEPS),
        5 | 24 => Op::Unmap(at(2)),
        6 | 25 => {
            let space = w.model.thread_space(me);
            let own = |s: SlotRef| w.path(object(w, s)).filter(|(s, _)| Some(*s) == space);
            let lowest = w
                .slots_where(|c| c.is_some_and(|c| c.kind == Kind::PageTable))
                .into_iter()
                .find(|s| own(*s).is_some_and(|(_, way)| way.len() == 3));
            let under = lowest.map_or(ObjId(0), |s| object(w, s));
            Op::Map(at(2), at(6), under, Access::Write, None)
        }
        7 | 23 => Op::Copy(at(0), at([5, 6][rng.below(2)]), any_rights(rng)),
        8 => Op::Move(at(6), at(5)),
        9 => Op::Suspend(at(6)),
        10 | 11 => slip(w, rng),
        _ => {
            let serves = rng.chance(35);
            speaks(w, rng, me, 3, serves)
        }
    }
}

/// The maker beside its walk.
struct Maker {
    stage: Stage,
    own_space: bool,
    /// How often the step was made already.
    again: usize,
    /// The birth stamp of the newest object as the last call of the
    /// maker had done its work. While it waits for other cores the
    /// memory it took back is free for anybody who can name it.
    newest: u64,
}

/// The birth stamp of the newest object there is.
fn newest(w: &World) -> u64 {
    let born = |id| w.model.obj_view(ObjId(id)).map_or(0, |o| o.born);
    (0..OBJS as u16).map(born).max().unwrap_or(0)
}

/// What the maker reaches through the CNode it shares.
const fn shared(index: u16) -> A {
    A {
        via: Some(3),
        index,
    }
}

impl Maker {
    fn cell_runs(&self, w: &World, p: Places) -> bool {
        let t = there(w, p.thread()).map(|c| c.obj);
        t.is_some() && (0..CORES).any(|c| w.cored().joined.running(c) == t)
    }

    /// Whether the cell is in a call that waits for other cores.
    fn cell_waits(&self, w: &World, p: Places) -> bool {
        let t = there(w, p.thread()).map(|c| c.obj);
        let joined = &w.cored().joined;
        t.is_some() && (0..CORES).any(|c| joined.running(c) == t && joined.is_waiting(c))
    }

    /// Whether a server runs on the cell's time.
    fn cell_lent(&self, w: &World, p: Places) -> bool {
        there(w, p.time()).is_some_and(|c| w.model.lent_of(c.obj).is_some())
    }

    fn next(&mut self, w: &World, rng: &mut Rng, p: Places, seen: &mut Free) -> Op {
        loop {
            match self.stage {
                Stage::Making(n) => match making(w, rng, p, n, self.own_space) {
                    Ok(Some(op)) => return op,
                    Ok(None) => self.stage = Stage::Making(n + 1),
                    Err(()) => {
                        seen.begun += 1;
                        self.stage = Stage::Running(8 + rng.below(40));
                    }
                },
                // Most often it waits until the cell is about
                // something on another core: that is the revoke the
                // walk is for.
                Stage::Running(0)
                    if there(w, p.thread()).is_some()
                        && !self.cell_runs(w, p)
                        && !self.cell_lent(w, p)
                        && self.again < 40
                        && rng.chance(95) =>
                {
                    self.again += 1;
                    return match rng.below(3) {
                        0 => Op::Resume(p.thread()),
                        1 => Op::SendAt(shared(3)),
                        _ => Op::CallUntil(shared(3), w.kernel.now() + 3),
                    };
                }
                Stage::Running(0) => {
                    self.stage = Stage::Ending(rng.below(6));
                    self.again = 0;
                    seen.ended_running += u64::from(self.cell_runs(w, p));
                    seen.ended_lent += u64::from(self.cell_lent(w, p));
                }
                // Or as it waits in the middle of a call of its own.
                Stage::Running(1..) if self.cell_waits(w, p) && rng.chance(60) => {
                    self.stage = Stage::Ending(rng.below(6));
                    self.again = 0;
                    seen.ended_running += 1;
                    seen.ended_waiting += 1;
                }
                // Or as a server runs on its time.
                Stage::Running(1..) if self.cell_lent(w, p) && rng.chance(25) => {
                    self.stage = Stage::Running(0);
                }
                Stage::Running(left) => {
                    self.stage = Stage::Running(left - 1);
                    // The server without time of its own while it waits
                    // for a caller, whose time it then runs on; and
                    // with it again, or with it as its reserve, where
                    // it is left with none.
                    let server = p.threads[1];
                    let waits = matches!(w.model.wait_of(server), Some(Wait::Receiving { .. }));
                    match (waits, w.model.sched_of(server).is_some()) {
                        (true, true) if rng.chance(60) => {
                            return Op::UnbindSched(p.servers_time());
                        }
                        (true, false) if rng.chance(20) => {
                            return Op::SetReserve(p.server(), Some(p.servers_time()));
                        }
                        (false, false) if rng.chance(70) => {
                            return Op::BindSched(p.server(), p.servers_time());
                        }
                        _ => {}
                    }
                    // A table goes from under the cell as it runs.
                    let table = there(w, p.tables())
                        .map(|c| slot(c.obj, 1 + rng.below(4) as u16))
                        .filter(|t| there(w, *t).is_some());
                    if let Some(t) = table.filter(|_| rng.chance(3)) {
                        return Op::Delete(t, TRAP_STEPS);
                    }
                    return match rng.below(6) {
                        0 => meddles(w, rng, p),
                        1 => Op::ConfigureBudget(
                            p.control(),
                            p.time(),
                            [9, 20, 29][rng.below(3)],
                            [30, 60][rng.below(2)],
                            rng.below(CORES) as u8,
                        ),
                        2 => Op::SendAt(shared(3)),
                        3 if p.schedules.is_some() => {
                            Op::SetReserve(p.thread(), rng.chance(70).then(|| p.time()))
                        }
                        3 => Op::SetReserve(p.thread(), None),
                        4 => Op::Seal(p.stubs()),
                        _ => Op::CallUntil(shared(3), w.kernel.now() + 6),
                    };
                }
                // One object before the rest, now and then.
                Stage::Ending(way @ 1..=4) => {
                    let first = [p.root(), p.tables(), p.thread(), p.time()][way - 1];
                    if there(w, first).is_some() {
                        return Op::Delete(first, TRAP_STEPS);
                    }
                    self.stage = Stage::Ending(0);
                }
                Stage::Ending(_) => return Op::Revoke(p.chunk(), TRAP_STEPS),
            }
        }
    }

    fn heard(
        &mut self,
        outcome: JoinOutcome,
        w: &World,
        rng: &mut Rng,
        p: Places,
        seen: &mut Free,
    ) {
        let done = outcome == JoinOutcome::Done;
        let more = matches!(outcome, JoinOutcome::Preempted | JoinOutcome::Busy);
        if !matches!(self.stage, Stage::Running(_)) {
            self.again = if more { self.again + 1 } else { 0 };
        }
        if let (Stage::Making(n), false) = (self.stage, more) {
            let made = seen.made.entry(n).or_default();
            made.0 += u64::from(done);
            made.1 += u64::from(!done);
            if !done {
                *seen.refused.entry(format!("{n} {outcome:?}")).or_default() += 1;
            }
        }
        match self.stage {
            // What is refused for good is left out, and what is held
            // back by another core is tried until it goes.
            Stage::Making(n) if !more || self.again > 60 => self.stage = Stage::Making(n + 1),
            Stage::Ending(1..=4) => {
                if !more {
                    self.stage = Stage::Ending(0);
                }
            }
            Stage::Ending(_) => {
                seen.unfinished += u64::from(more);
                if done {
                    // The one capability to the memory is left and
                    // nothing made from it is.
                    let chunk = there(w, p.chunk()).map(|c| c.obj);
                    for id in 0..OBJS as u16 {
                        let o = w.model.obj_view(ObjId(id)).unwrap();
                        assert!(
                            chunk.is_none()
                                || o.parent != chunk
                                || o.dying
                                || o.held != 0
                                || o.born > self.newest,
                            "{o:?} is left of the cell"
                        );
                    }
                    seen.ended += 1;
                    self.own_space = rng.chance(50);
                    self.stage = Stage::Making(0);
                } else if !more {
                    self.stage = Stage::Making(0);
                }
            }
            _ => {}
        }
    }
}

/// What the machine does between two entries of programs.
fn machine(w: &mut World, rng: &mut Rng, core: usize, seen: &mut Free) {
    match rng.below(100) {
        0..=34 => {
            let mapped: Vec<SlotRef> = w.mappings().into_iter().map(|(s, ..)| s).collect();
            if let Some(s) = rng.pick(&mapped) {
                seen.touches += 1;
                if rng.chance(75) {
                    w.touch(core, s);
                } else {
                    w.cached_touch(Some(core), s);
                }
            }
        }
        35..=74 => {
            w.serve(core);
        }
        75..=89 => {
            w.advance([1, 2, 3, 7][rng.below(4)]);
            let first = rng.below(CORES);
            for k in 0..CORES {
                if rng.chance(80) {
                    seen.fired += u64::from(w.expire((first + k) % CORES));
                }
            }
        }
        90..=93 => {
            w.retime(core);
        }
        94..=96 => {
            w.stray(core);
        }
        _ => {
            w.save_registers(core);
        }
    }
}

/// One world of the walk, for so many steps.
fn runs_freely(seed: u64, steps: u64, seen: &mut Free) {
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let (mut w, p) = free_world(seed);
    let mut maker = Maker {
        stage: Stage::Making(0),
        own_space: seed % 2 == 0,
        again: 0,
        newest: 0,
    };
    // Cores whose waiting call is the maker's.
    let mut asked = [false; CORES];
    for _ in 0..steps {
        let alive = |t: ObjId| {
            w.model
                .obj_view(t)
                .is_ok_and(|o| o.kind == Some(Kind::Thread))
        };
        if !alive(p.threads[0]) || there(&w, p.chunk()).is_none() {
            seen.lost += 1;
            break;
        }
        seen.steps += 1;
        let core = rng.below(CORES);
        let running = |w: &World, c| w.cored().joined.running(c);
        let busy = (0..CORES).filter(|c| running(&w, *c).is_some()).count();
        if busy >= 2 {
            seen.together[busy - 2] += 1;
        }
        let lent = w.slots_where(|c| {
            c.is_some_and(|c| c.kind == Kind::SchedContext && w.model.lent_of(c.obj).is_some())
        });
        seen.lent += u64::from(!lent.is_empty());
        let deep = |s: &SlotRef| {
            w.model
                .lent_of(object(&w, *s))
                .is_some_and(|(depth, _)| depth > 1)
        };
        seen.deep += u64::from(lent.iter().any(deep));
        let threads = (0..OBJS as u16).map(ObjId);
        seen.owing += u64::from(threads.into_iter().any(|t| w.model.turns_owed(t) != 0));
        if let Some([_, spare, _]) = p.schedules {
            let level = |t: ObjId| w.model.priority_of(t).map(|(level, _)| level);
            let pair = there(&w, spare).and_then(|c| w.model.second_of(c.obj).map(|v| (c.obj, v)));
            seen.paired += u64::from(pair.is_some());
            seen.turned += u64::from(pair.is_some_and(|(_, (_, _, current))| current));
            for s in &lent {
                let s = object(&w, *s);
                let in_pair = pair.is_some_and(|(spare, (first, ..))| s == spare || s == first);
                seen.lent_pair += u64::from(in_pair);
                let on = w.model.obj_view(s).ok().and_then(|o| o.sched);
                let runs = on.and_then(level);
                let lender = w.model.first_lender_of(s).and_then(level);
                seen.lent_across += u64::from(runs.is_some() && lender.is_some() && runs != lender);
            }
        }
        // Nobody runs: the time to the next timer goes by at once.
        if busy == 0 && !(0..CORES).any(|c| w.cored().joined.is_waiting(c)) {
            seen.empty += 1;
            for core in 0..CORES {
                w.halt(core);
            }
            let next = (0..CORES).filter_map(|c| w.cored().joined.armed(c)).min();
            let now = w.kernel.now();
            w.advance(next.map_or(1, |at| at.saturating_sub(now)).max(1));
            for core in 0..CORES {
                w.serve(core);
                w.retime(core);
                seen.fired += u64::from(w.expire(core));
            }
            continue;
        }
        if rng.chance(30) {
            machine(&mut w, &mut rng, core, seen);
            continue;
        }
        if w.cored().joined.is_waiting(core) {
            let outcome = w.retire(core);
            if let Some(o) = outcome.filter(|o| *o != JoinOutcome::Waiting) {
                if std::mem::take(&mut asked[core]) {
                    maker.heard(o, &w, &mut rng, p, seen);
                }
            }
            continue;
        }
        if w.cored().joined.is_idle(core) {
            // Halted, and woken if it was told.
            if !w.halt(core) || rng.chance(30) {
                w.serve(core);
            }
            continue;
        }
        let Some(me) = running(&w, core) else {
            w.take(core);
            continue;
        };
        w.actor = Some(me);
        let stays = p.threads.iter().position(|t| *t == me);
        // Not a call at all: a fault, a system call of another
        // kernel, or the rest of its turn given up.
        if stays.is_none() && rng.chance(14) {
            if rng.chance(50) {
                seen.faults += 1;
                w.call_on(core, &Op::Faulted);
            } else {
                seen.foreign += 1;
                w.trap(core, 3 + rng.below(5));
            }
            continue;
        }
        if rng.chance(4) {
            w.yield_core(core);
            continue;
        }
        // In a quarter of the worlds the cell and the client call
        // anything with anything, much of the time.
        let any = seed % 8 >= 6
            && (stays.is_none() && rng.chance(70) || stays == Some(2) && rng.chance(40));
        let any = any.then(|| anything(&w, &mut rng, me)).flatten();
        let slips = rng.chance(if stays == Some(0) { 3 } else { 15 });
        let of_any = any.is_some();
        let (op, of_maker) = if let Some(op) = any {
            (op, false)
        } else if slips {
            (slip(&w, &mut rng), false)
        } else {
            match stays {
                Some(0) => (maker.next(&w, &mut rng, p, seen), true),
                Some(1) if p.schedules.is_some() && rng.chance(25) => {
                    let has = p.schedules.expect("looked at");
                    (schedules(&w, &mut rng, p, has), false)
                }
                Some(1) if rng.chance(25) => (meddles(&w, &mut rng, p), false),
                Some(n) => (speaks(&w, &mut rng, me, 2, n == 1), false),
                None => (cell(&w, &mut rng, me), false),
            }
        };
        w.cored_mut().on = Some(rng.below(CORES) as u8);
        if !can_make(&w, &op) {
            // It has no address for what it wants: the maker leaves
            // the step out, the others think again.
            if of_maker {
                maker.heard(JoinOutcome::Stepped, &w, &mut rng, p, seen);
            }
            continue;
        }
        seen.slips += u64::from(slips);
        seen.calls += 1;
        let target = there(&w, p.thread()).map(|c| c.obj);
        let elsewhere = (0..CORES).any(|c| c != core && running(&w, c) == target);
        let about = matches!(op, Op::Suspend(t) | Op::Resume(t) | Op::Delete(t, _)
            | Op::ReadRegisters(t) | Op::BindSched(t, _) if t == p.thread());
        seen.meddled += u64::from(target.is_some() && elsewhere && about);
        let outcome = w.call_on(core, &op);
        if of_maker {
            maker.newest = newest(&w);
        }
        if of_any {
            seen.any[0] += 1;
            seen.any[1] += u64::from(outcome == Some(JoinOutcome::Done));
        }
        if outcome == Some(JoinOutcome::Done) && p.schedules.is_some() {
            let what = match op {
                Op::SetSchedPriority(..) => Some(0),
                Op::SetPriority(..) => Some(1),
                Op::SetSecond(.., Some(_)) => Some(2),
                Op::SetSecond(.., None) => Some(3),
                _ => None,
            };
            if let Some(n) = what {
                seen.ranked[n] += 1;
            }
        }
        match outcome {
            Some(JoinOutcome::Waiting) => asked[core] = of_maker,
            Some(o) if of_maker => maker.heard(o, &w, &mut rng, p, seen),
            _ => {}
        }
    }
    w.settle();
}

/// Says which world failed: it can be run alone by its number.
struct Named(u64);

impl Drop for Named {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("in the free world COLUMEN_WORLD={}", self.0);
        }
    }
}

/// The worlds of one half, each with its own seed.
fn walk(half: u64) {
    const PER_WORLD: u64 = 2_500;
    let only: Option<u64> = std::env::var("COLUMEN_WORLD")
        .ok()
        .and_then(|s| s.parse().ok());
    // Thirty in the gate's run, fifteen in each half.
    let worlds = (steps() / PER_WORLD * 3 / 16).max(4);
    let mut seen = Free::default();
    let seeds = (1..=worlds).filter(|s| s % 2 == half);
    for seed in seeds.filter(|s| only.is_none_or(|o| o == *s)) {
        let _named = Named(seed);
        runs_freely(seed, PER_WORLD, &mut seen);
    }
    seen.methods = METHODS_SEEN.with_borrow(std::collections::BTreeMap::len);
    println!("{seen:?}");
    if only.is_some() || worlds < 30 {
        return;
    }
    // Every step of making a cell was done, and none of what the walk
    // is for has gone from it: cells taken down as another core ran
    // them and as a server ran on their time, revokes that took more
    // than one call, faults, foreign calls, three cores at once.
    for n in 1..=31 {
        assert!(seen.made.get(&n).is_some_and(|m| m.0 > 0), "step {n}");
    }
    assert!(seen.ended > 20 && seen.ended_running > 5 && seen.ended_lent > 0);
    assert!(seen.ended_waiting > 0);
    assert!(seen.unfinished > 10 && seen.lent > 300 && seen.meddled > 10);
    assert!(seen.faults > 20 && seen.foreign > 20 && seen.fired > 100);
    assert!(seen.together[0] > 2_000 && seen.together[1] > 200);
    assert!(seen.calls > 5_000 && seen.slips > 200 && seen.methods > 20);
    // Levels, pairs and calls of anything on anything.
    assert!(seen.ranked.iter().all(|n| *n > 3) && seen.any[1] > 10);
    assert!(seen.paired > 2_000 && seen.turned > 20 && seen.lent_pair > 50);
    assert!(seen.lent_across > 200 && seen.deep > 5 && seen.owing > 20);
    assert!(seen.lost * 10 < worlds, "{} worlds lost", seen.lost);
}

/// Three cores run programs that pick their own calls, and the kernel
/// and the model agree after every step. In two halves, which run
/// beside each other.
#[test]
fn programs_run_freely_on_three_cores_alike_in_both() {
    walk(0);
}

/// The other half of the worlds.
#[test]
fn other_programs_run_freely_on_three_cores_alike_in_both() {
    walk(1);
}
