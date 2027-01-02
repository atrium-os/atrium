//! The short path of a call and its answer (core spec §4v, C-D9): the
//! usual `Call` and `ReplyRecv`, made with few questions.
//!
//! Each has two parts. [`Kernel::short_call`] and
//! [`Kernel::short_answer`] only read, and say "not this one" at the
//! first thing that is not the usual case: the general path is then
//! asked as if nothing had been. [`Kernel::short_go`] only writes.
//! What it leaves is word for word what the general path leaves of
//! the same state, in the kernel's memory, in the kernel itself and in
//! what the hardware is told, in its order. The lockstep holds it to
//! that at every trap of its walks.

use crate::clock::Counted;
use crate::cores::{Hardware, Run, Trapped};
use crate::handle::Header;
use crate::kernel::{has, Kernel, SlotName};
use crate::layout::{core_block as cb, endpoint, sched, thread};
use crate::lend::MAX_LEND_DEPTH;
use crate::mem::{Fault, Mem, Phys};
use crate::object::Waiting;
use crate::wait::{Accept, Message, MAX_MESSAGE_CAPS};
use columen_abi::{ObjectType, Rights, SlotAddr, Taking};

/// Which of the conditions of the usual case was not met.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NotShort {
    /// The core waits for a record, or does not run the thread with
    /// what it took it with.
    Core,
    /// The message carries more than registers, the call does not wait,
    /// or a slot named for a capability is not free.
    Message,
    /// A name is not one of the root CNode, or not of what is asked.
    Name,
    /// Nobody waits as the usual case has it.
    Partner,
    /// The time of one of the two is not the usual.
    Time,
    /// Another thread is ready at the level of the next, or above.
    Ready,
    /// Memory that is being taken back.
    Memory,
    /// Something of the kernel's own did not verify: the general path
    /// finds it again and says so.
    Odd,
}

impl NotShort {
    /// How many there are.
    pub const COUNT: usize = 8;

    /// Each in its place.
    pub const ALL: [NotShort; NotShort::COUNT] = [
        NotShort::Core,
        NotShort::Message,
        NotShort::Name,
        NotShort::Partner,
        NotShort::Time,
        NotShort::Ready,
        NotShort::Memory,
        NotShort::Odd,
    ];
}

impl From<Fault> for NotShort {
    fn from(_: Fault) -> NotShort {
        NotShort::Odd
    }
}

/// `yes`, or why not.
fn need(yes: bool, why: NotShort) -> Result<(), NotShort> {
    if yes {
        Ok(())
    } else {
        Err(why)
    }
}

/// A thread that verified, and where its body is.
#[derive(Clone, Copy, Debug)]
struct Thread {
    head: Header,
    body: Phys,
}

/// The thread the core runs, which made the trap.
#[derive(Clone, Copy, Debug)]
struct Now {
    core: u32,
    block: Phys,
    me: Thread,
    /// Its root CNode, and the word its wait keeps of what it takes.
    root: Header,
    accept: Accept,
    into: Slots,
    /// Whether a revoke of its own is not finished: a wait gives that
    /// up.
    revokes: bool,
    /// When its wait ends without an answer.
    until: u64,
    /// Its SchedContext, and what it ran on it that is not counted.
    time: Header,
    counted: Option<Counted>,
    used: u64,
    /// Through how many Reply objects that time was lent to it.
    deep: u64,
}

/// The slots a thread names for the capabilities of a message.
type Slots = [Option<SlotAddr>; MAX_MESSAGE_CAPS];

/// The thread the core goes on with.
#[derive(Clone, Copy, Debug)]
struct Next {
    me: Thread,
    /// Whether its wait named slots, which are free now.
    named: bool,
    /// Whether that wait has a deadline.
    timed: bool,
    run: Run,
    space: Header,
    top: Header,
    time: Header,
    counted: Option<Counted>,
}

/// What the two are to each other.
#[derive(Clone, Copy, Debug)]
enum Between {
    /// The one that ran calls the one that goes on.
    Call {
        badge: u64,
        lends: bool,
        listens: Option<Header>,
        below: bool,
    },
    /// The one that ran answers the one that goes on, and receives.
    Answer {
        at: SlotAddr,
        by: SlotAddr,
        lent: bool,
        reserve: Option<u32>,
        listens: Option<Header>,
    },
}

/// A call that the short path can make: all that was read for it.
#[derive(Clone, Copy, Debug)]
pub struct Short {
    now: Now,
    next: Next,
    endpoint: Header,
    reply: Header,
    between: Between,
}

impl Short {
    /// Whether it is an answer and the receive after it, not a call.
    #[must_use]
    pub const fn answers(&self) -> bool {
        matches!(self.between, Between::Answer { .. })
    }
}

impl<M: Mem> Kernel<M> {
    fn at(&self, t: Thread, n: u64) -> Result<u64, Fault> {
        self.mem.load(t.body.word(n).ok_or(Fault::Corrupt(t.body))?)
    }

    fn put(&mut self, t: Thread, n: u64, word: u64) -> Result<(), Fault> {
        let at = t.body.word(n).ok_or(Fault::Corrupt(t.body))?;
        self.mem.store(at, word)
    }

    /// A thread that could run but for a wait and its time, or `why`
    /// not.
    fn alive(&self, head: Header, why: NotShort) -> Result<Thread, NotShort> {
        need(head.kind(&self.mem)? == ObjectType::Thread, NotShort::Odd)?;
        let body = head.body(&self.mem)?;
        let me = Thread { head, body };
        let alive = head.caps(&self.mem)? != 0
            && !head.is_dying(&self.mem)?
            && self.at(me, thread::STARTED)? == 1;
        need(alive, why)?;
        Ok(me)
    }

    /// The time of a thread, if it is time on this core that is
    /// neither a reserve nor one of a pair and has something left
    /// beyond `used`.
    fn plain_time(
        &self,
        core: u32,
        s: Header,
        used: u64,
    ) -> Result<(Header, Option<Counted>), NotShort> {
        need(
            s.has_time(&self.mem)?
                && s.sched_core(&self.mem)? == core
                && self.sched_load(s, sched::RESERVE)? == 0,
            NotShort::Time,
        )?;
        let Some((budget, period)) = self.slice_of(s)? else {
            return Ok((s, None));
        };
        need(
            budget != 0 && self.sched_load(s, sched::LEFT)? > used,
            NotShort::Time,
        )?;
        let sched = self.stamped(s)?;
        let counted = Counted {
            sched,
            budget,
            period,
            core,
        };
        Ok((s, Some(counted)))
    }

    /// What the core runs and the root CNode of that thread: enough
    /// to see what a trap names, which most often says already that it
    /// is a call of the kernel's own.
    fn short_maker(&self, core: u32) -> Result<(Phys, Run, Header, Header), NotShort> {
        need(self.queues(), NotShort::Core)?;
        let block = self.block(core)?;
        let r = self.run_of(block)?.ok_or(NotShort::Core)?;
        let head =
            Header::lookup(&self.mem, self.keys, r.thread.0, r.thread.1)?.ok_or(NotShort::Core)?;
        let root = self.thread_root(head)?.ok_or(NotShort::Name)?;
        Ok((block, r, head, root))
    }

    /// The thread the core runs, if it can make this trap: what
    /// [`Kernel::run_unsettled`] and [`Kernel::judge_trap`] ask.
    fn short_now(
        &self,
        core: u32,
        ((at, length), until): ((u64, u64), u64),
        (block, r, head, root): (Phys, Run, Header, Header),
    ) -> Result<Now, NotShort> {
        let quiet = self.block_word(block, cb::STARTED)? != 0
            && !self.has_record(block)?
            && self.block_word(block, cb::WAITED)? == 0;
        need(quiet, NotShort::Core)?;
        // A thread that made a trap runs, on this core, in the address
        // space the core has loaded.
        let runs = self.block_word(block, cb::IDLE)? == 0
            && self.block_word(block, cb::WAITS_FROM)? == 0
            && self.registers_of(block)? == Some(r.thread);
        need(runs, NotShort::Odd)?;
        // Another core may have stopped it or changed what it runs
        // with, and this one not have heard.
        let me = self.alive(head, NotShort::Core)?;
        need(self.at(me, thread::WAIT)? == 0, NotShort::Odd)?;
        let space = self.thread_space(head)?.ok_or(NotShort::Core)?;
        let top = space.top(&self.mem, self.keys)?.ok_or(NotShort::Core)?;
        need(
            self.stamped(space)? == r.space && self.stamped(top)? == r.root,
            NotShort::Core,
        )?;
        need(
            self.trapped(space, at, length)? == Trapped::Call,
            NotShort::Core,
        )?;
        need(until > self.time, NotShort::Message)?;
        let used = self.run_since(block)?;
        let time = head.sched(&self.mem, self.keys)?.ok_or(NotShort::Time)?;
        let (time, counted) = self.plain_time(core, time, used)?;
        need(
            r.sched == Some(self.stamped(time)?) && counted == self.count_of(core, block)?,
            NotShort::Core,
        )?;
        let (into, accept) = self.short_taking(head, root)?;
        let revokes = self.at(me, thread::REVOKING)? != 0;
        Ok(Now {
            core,
            block,
            me,
            root,
            accept,
            into,
            revokes,
            until,
            time,
            counted,
            used,
            deep: time.lent_depth(&self.mem)?,
        })
    }

    /// The slots the thread that made the trap names for capabilities
    /// that may come, which are free, and what it accepts of them.
    fn short_taking(&self, head: Header, root: Header) -> Result<(Slots, Accept), NotShort> {
        let mut into = [None; MAX_MESSAGE_CAPS];
        let Some(word) = self.buffer_word(head, columen_abi::buffer::TAKING)? else {
            return Ok((into, Accept::ANY));
        };
        let taking = Taking::from_raw(word).ok_or(NotShort::Message)?;
        if taking.slots() != 0 {
            let count = usize::from(taking.slots());
            for (n, place) in (0u16..).zip(into.iter_mut()).take(count) {
                let at = columen_abi::buffer::TAKEN.saturating_add(n);
                let word = self.buffer_word(head, at)?.ok_or(NotShort::Message)?;
                *place = Some(SlotAddr::from_raw(word));
            }
            self.receiving_slots(Some(root), &into)
                .map_err(|_| NotShort::Message)?;
        }
        Ok((into, Accept::said(taking)))
    }

    /// The object of a capability in a slot of the root CNode itself,
    /// with the slot's badge.
    fn short_name(
        &self,
        root: Header,
        name: SlotAddr,
        kind: ObjectType,
        right: Rights,
    ) -> Result<(Header, u64), NotShort> {
        need(name.cnode().is_none(), NotShort::Name)?;
        let index = name.index();
        let at = self
            .validate(SlotName { cnode: root, index })
            .map_err(|_| NotShort::Name)?;
        let cap = self.cap(at)?.ok_or(NotShort::Name)?;
        need(
            !cap.zombie && cap.kind == kind && has(cap.rights, right),
            NotShort::Name,
        )?;
        Ok((cap.object, at.badge(&self.mem)?))
    }

    /// Whether the wait of the thread names slots for capabilities.
    fn named_slots(&self, t: Thread) -> Result<bool, Fault> {
        Ok(thread::INTO_NAMED.get(self.at(t, thread::WAIT_ACCEPT)?) != 0)
    }

    /// Whether anybody may begin to wait at the object now.
    fn standing(&self, h: Header) -> Result<(), NotShort> {
        match h.parent(&self.mem, self.keys)? {
            Some(memory) if self.blocked(memory)? => Err(NotShort::Memory),
            _ => Ok(()),
        }
    }

    /// The core can go on with `me` on `time`, and nobody else is
    /// before it.
    fn short_next(
        &self,
        now: &Now,
        me: Thread,
        (time, counted): (Header, Option<Counted>),
    ) -> Result<Next, NotShort> {
        let level = u32::from(self.level_of(me.head)?);
        let before = self
            .block_word(now.block, cb::READY_LEVELS)?
            .checked_shr(level);
        need(before == Some(0), NotShort::Ready)?;
        need(
            self.at(me, thread::READY)? == 0
                && thread::TURNS_OWED.get(self.at(me, thread::RANK)?) == 0
                && thread::UNTOLD.get(self.at(me, thread::FAULTS)?) == 0
                && thread::FAULT_WAIT.get(self.at(me, thread::FAULTS)?) == 0,
            NotShort::Partner,
        )?;
        let named = self.named_slots(me)?;
        let timed = thread::TIMED.get(self.at(me, thread::TIMER)?) != 0;
        let space = self.thread_space(me.head)?.ok_or(NotShort::Partner)?;
        let top = space.top(&self.mem, self.keys)?.ok_or(NotShort::Partner)?;
        need(
            !self.registers_elsewhere(now.core, me.head)?,
            NotShort::Partner,
        )?;
        let run = Run {
            thread: self.stamped(me.head)?,
            space: self.stamped(space)?,
            root: self.stamped(top)?,
            sched: Some(self.stamped(time)?),
        };
        Ok(Next {
            me,
            named,
            timed,
            run,
            space,
            top,
            time,
            counted,
        })
    }

    /// Whether the usual case of a `Call` is what the core's thread
    /// asks for: `via` names an endpoint, the message is in registers.
    /// `trap` is where the trap was made and how long its instruction
    /// is, `until` the call's deadline.
    ///
    /// # Errors
    /// NotShort not: the general path is to be asked.
    pub fn short_call(
        &self,
        core: u32,
        (trap, until): ((u64, u64), u64),
        via: SlotAddr,
    ) -> Result<Short, NotShort> {
        let maker = self.short_maker(core)?;
        let (endpoint, badge) =
            self.short_name(maker.3, via, ObjectType::Endpoint, Rights::WRITE)?;
        let now = self.short_now(core, (trap, until), maker)?;
        self.standing(endpoint)?;
        let (first, root, receivers) = endpoint
            .queue(&self.mem, self.keys)?
            .ok_or(NotShort::Partner)?;
        need(receivers && first == root, NotShort::Partner)?;
        // Nobody who was stopped waits.
        let me = self.alive(first, NotShort::Odd)?;
        // Alone in the line: no thread beside it or above.
        let alone = self.at(me, thread::QUEUE_PREV)? == 0 && self.at(me, thread::QUEUE_NEXT)? == 0;
        need(alone, NotShort::Partner)?;
        need(self.at(me, thread::QUEUE_UP)? == 0, NotShort::Odd)?;
        let Some(Waiting::Receiving(at, reply)) = first.wait(&self.mem, self.keys)? else {
            return Err(NotShort::Odd);
        };
        need(at == endpoint, NotShort::Odd)?;
        // What it waits by still names both, and the slots it named
        // for capabilities that might come are free still.
        let theirs = self.rooted(first)?;
        let by = SlotAddr::from_raw(self.at(me, thread::WAIT_VIA)?);
        let (named, _) = self.short_name(theirs, by, ObjectType::Endpoint, Rights::READ)?;
        need(named == endpoint, NotShort::Name)?;
        let by = SlotAddr::from_raw(self.at(me, thread::WAIT_BY)?);
        let (named, _) = self.short_name(theirs, by, ObjectType::Reply, Rights::WRITE)?;
        need(named == reply, NotShort::Name)?;
        if self.named_slots(me)? {
            let into = self.wait_names(first)?.into;
            self.receiving_slots(Some(theirs), &into)
                .map_err(|_| NotShort::Message)?;
        }
        let (time, lends) = match first.sched(&self.mem, self.keys)? {
            Some(s) => (self.plain_time(core, s, 0)?, false),
            None => {
                need(now.deep < MAX_LEND_DEPTH, NotShort::Time)?;
                ((now.time, now.counted), true)
            }
        };
        let next = self.short_next(&now, me, time)?;
        let below = self.level_of(now.me.head)? > self.level_of(first)?;
        let between = Between::Call {
            badge,
            lends,
            listens: first.listens(&self.mem, self.keys)?,
            below,
        };
        Ok(Short {
            now,
            next,
            endpoint,
            reply,
            between,
        })
    }

    /// Whether the usual case of a `ReplyRecv` is what the core's
    /// thread asks for: `by` names the Reply object that holds the
    /// caller, `at` the endpoint; the answer is in registers.
    ///
    /// # Errors
    /// NotShort not: the general path is to be asked.
    pub fn short_answer(
        &self,
        core: u32,
        (trap, until): ((u64, u64), u64),
        (at, by): (SlotAddr, SlotAddr),
    ) -> Result<Short, NotShort> {
        let maker = self.short_maker(core)?;
        let now = self.short_now(core, (trap, until), maker)?;
        let server = now.me.head;
        let (reply, _) = self.short_name(now.root, by, ObjectType::Reply, Rights::WRITE)?;
        let (endpoint, _) = self.short_name(now.root, at, ObjectType::Endpoint, Rights::READ)?;
        self.standing(endpoint)?;
        need(
            endpoint.queue(&self.mem, self.keys)?.is_none(),
            NotShort::Partner,
        )?;
        let caller = reply.held(&self.mem, self.keys)?.ok_or(NotShort::Partner)?;
        need(
            caller.wait(&self.mem, self.keys)? == Some(Waiting::Answering(reply)),
            NotShort::Odd,
        )?;
        let me = self.alive(caller, NotShort::Odd)?;
        let listens = self.bound_of(server)?;
        if let Some(n) = listens {
            need(
                n.signalled(&self.mem)? == 0 && n.waiter(&self.mem, self.keys)?.is_none(),
                NotShort::Partner,
            )?;
            self.standing(n)?;
        }
        let lent = reply.lent(&self.mem, self.keys)?;
        let time = match lent {
            // The time the server runs on is the caller's, and came
            // to it through this Reply object.
            Some(s) => {
                let whole = s == now.time && s.lent(&self.mem, self.keys)? == Some(reply);
                need(whole, NotShort::Time)?;
                need(self.at(me, thread::SCHED)? == 0, NotShort::Odd)?;
                (s, now.counted)
            }
            None => {
                let s = caller.sched(&self.mem, self.keys)?.ok_or(NotShort::Time)?;
                self.plain_time(core, s, 0)?
            }
        };
        let reserve = match (lent, server.reserve(&self.mem, self.keys)?) {
            (Some(_), Some(r)) => {
                need(r.sched(&self.mem, self.keys)?.is_none(), NotShort::Odd)?;
                Some(r.sched_core(&self.mem)?)
            }
            _ => None,
        };
        let next = self.short_next(&now, me, time)?;
        let between = Between::Answer {
            at,
            by,
            lent: lent.is_some(),
            reserve,
            listens,
        };
        Ok(Short {
            now,
            next,
            endpoint,
            reply,
            between,
        })
    }

    fn put_line(&mut self, e: Header, n: u64, word: u64) -> Result<(), Fault> {
        let at = e.endpoint_word(&self.mem, n)?;
        self.mem.store(at, word)
    }

    /// What a wait keeps of the names it was made with.
    fn put_names(
        &mut self,
        t: Thread,
        root: (u64, u64),
        (via, by): (u64, u64),
        accept: u64,
    ) -> Result<(), Fault> {
        self.put(t, thread::WAIT_ROOT, root.0)?;
        self.put(t, thread::WAIT_ROOT_BORN, root.1)?;
        self.put(t, thread::WAIT_VIA, via)?;
        self.put(t, thread::WAIT_BY, by)?;
        self.put(t, thread::WAIT_ACCEPT, accept)
    }

    /// The slots the thread that made the trap names, which its wait
    /// keeps: the word for [`thread::WAIT_ACCEPT`]. The words are
    /// nought for a slot it does not name, as every wait leaves them.
    fn put_slots(&mut self, now: &Now) -> Result<u64, Fault> {
        let corrupt = Fault::Corrupt(now.me.body);
        let mut named = 0u64;
        for (n, slot) in (0u32..).zip(&now.into) {
            let Some(slot) = slot else { continue };
            named |= 1u64.checked_shl(n).ok_or(corrupt)?;
            let at = thread::WAIT_INTO.checked_add(u64::from(n));
            self.put(now.me, at.ok_or(corrupt)?, slot.raw())?;
        }
        let word = now.accept.word();
        word.and_then(|w| thread::INTO_NAMED.set(w, named))
            .ok_or(corrupt)
    }

    /// The meeting of a caller with the receiver it waits for.
    fn meet(
        &mut self,
        c: &Short,
        lends: bool,
        (badge, listens): (u64, Option<Header>),
        below: bool,
    ) -> Result<(), Fault> {
        let (caller, receiver) = (c.now.me, c.next.me);
        // The receiver leaves the line and the notification.
        self.put_line(c.endpoint, endpoint::HEAD, 0)?;
        self.put_line(c.endpoint, endpoint::ROOT, 0)?;
        self.put(receiver, thread::QUEUE_HEIGHT, 0)?;
        if let Some(n) = listens {
            n.set_waiter(&mut self.mem, None)?;
            receiver.head.set_listens(&mut self.mem, None)?;
        }
        // The Reply object holds the caller.
        c.reply.set_held(&mut self.mem, Some(caller.head))?;
        c.reply.count_one(&mut self.mem, false)?;
        c.reply.set_taker(&mut self.mem, Some(c.next.run.thread))?;
        caller
            .head
            .set_wait(&mut self.mem, Some(Waiting::Answering(c.reply)))?;
        let root = self.stamped(c.now.root)?;
        let accept = self.put_slots(&c.now)?;
        self.put_names(caller, root, (0, 0), accept)?;
        if below {
            self.below = self.below.saturating_add(1);
        }
        // For whom it is, asked while the caller has its own time.
        let whom = self.makes_for(caller.head)?;
        self.takes_from(receiver.head, (badge, whom), Some(c.reply))?;
        if lends {
            // (Its deadline goes where the time does: `lenders_follow`,
            // when the core counts for the receiver.)
            let s = c.now.time;
            caller.head.set_sched(&mut self.mem, None)?;
            receiver.head.set_sched(&mut self.mem, Some(s))?;
            s.set_sched(&mut self.mem, Some(receiver.head))?;
            c.reply.set_lent(&mut self.mem, Some(s))?;
            // Time that was lent to the caller is lent on.
            let outer = s.lent(&self.mem, self.keys)?;
            c.reply.set_lent_outer(&mut self.mem, outer)?;
            s.set_lent(&mut self.mem, Some(c.reply))?;
            s.set_lent_depth(&mut self.mem, c.now.deep.saturating_add(1))?;
        }
        Ok(())
    }

    /// The answer to a caller, and the server's next receive.
    fn part(
        &mut self,
        c: &Short,
        (at, by): (SlotAddr, SlotAddr),
        (lent, reserve): (bool, Option<u32>),
        listens: Option<Header>,
    ) -> Result<(), Fault> {
        let (server, caller) = (c.now.me, c.next.me);
        self.was_answered(c.reply)?;
        c.reply.set_taker(&mut self.mem, None)?;
        c.reply.count_one(&mut self.mem, true)?;
        if lent {
            let s = c.now.time;
            c.reply.set_lent(&mut self.mem, None)?;
            let outer = c.reply.lent_outer(&self.mem, self.keys)?;
            c.reply.set_lent_outer(&mut self.mem, None)?;
            s.set_lent(&mut self.mem, outer)?;
            let less = c.now.deep.checked_sub(1).ok_or(Fault::Corrupt(s.at()))?;
            s.set_lent_depth(&mut self.mem, less)?;
            // The server goes on with its reserve in between, if it
            // has one, and that core is where its time was last.
            self.timer_stays(server.head, reserve.unwrap_or(c.now.core))?;
            server.head.set_sched(&mut self.mem, None)?;
            caller.head.set_sched(&mut self.mem, Some(s))?;
            s.set_sched(&mut self.mem, Some(caller.head))?;
        }
        // The server comes to the end of an empty line.
        self.stamp()?;
        let line = c.endpoint.endpoint_word(&self.mem, endpoint::JOINED)?;
        let number = self.mem.load(line)?;
        let more = number.checked_add(1).ok_or(Fault::Corrupt(line))?;
        self.mem.store(line, more)?;
        self.put(server, thread::QUEUE_NUMBER, number)?;
        self.put(server, thread::QUEUE_HEIGHT, 1)?;
        let raw = server.head.at().raw();
        self.put_line(c.endpoint, endpoint::ROOT, raw)?;
        c.endpoint
            .set_first(&mut self.mem, Some((server.head, true)))?;
        c.reply.set_held(&mut self.mem, Some(server.head))?;
        let wait = Waiting::Receiving(c.endpoint, c.reply);
        server.head.set_wait(&mut self.mem, Some(wait))?;
        if let Some(n) = listens {
            n.set_waiter(&mut self.mem, Some(server.head))?;
            server.head.set_listens(&mut self.mem, Some(n))?;
        }
        // Whatever call that was cut it went on with is behind it, and
        // so is whoever called it.
        self.takes_from(server.head, (0, 0), None)?;
        self.put(server, thread::CUT_FOR, 0)?;
        self.put(server, thread::CUT_FOR.saturating_add(1), 0)?;
        let root = self.stamped(c.now.root)?;
        let accept = self.put_slots(&c.now)?;
        self.put_names(server, root, (at.raw(), by.raw()), accept)?;
        self.set_heard(server.head, false)
    }

    /// Make the call that [`Kernel::short_call`] or
    /// [`Kernel::short_answer`] found to be the usual case, with its
    /// message, and go on with the other thread. Nothing of the
    /// kernel may have changed in between.
    ///
    /// # Errors
    /// A fault of the kernel's own: the machine stops.
    pub fn short_go<H: Hardware>(
        &mut self,
        hw: &mut H,
        c: &Short,
        message: Message,
    ) -> Result<(), Fault> {
        let (core, block) = (c.now.core, c.now.block);
        let next = c.next;
        // A thread that waits cannot be relied on to finish a revoke.
        if c.now.revokes {
            self.give_up(c.now.me.head)?;
        }
        if next.timed {
            self.timer_end(next.me.head)?;
        }
        let badge = match c.between {
            Between::Call {
                badge,
                lends,
                listens,
                below,
            } => {
                self.meet(c, lends, (badge, listens), below)?;
                badge
            }
            Between::Answer {
                at,
                by,
                lent,
                reserve,
                listens,
            } => {
                self.part(c, (at, by), (lent, reserve), listens)?;
                0
            }
        };
        self.timer_begin(c.now.me.head, c.now.until)?;
        // The other's wait has ended.
        next.me.head.set_wait(&mut self.mem, None)?;
        self.put_names(next.me, (0, 0), (0, 0), 0)?;
        if next.named {
            for n in thread::WAIT_INTO..thread::WAIT_ACCEPT {
                self.put(next.me, n, 0)?;
            }
        }
        self.put(next.me, thread::READY_AT, self.time)?;
        self.put(next.me, thread::JOINED, self.entry)?;
        hw.load_root(&self.mem, core, None);
        // What the one ran is counted, and the core counts for the
        // other from now.
        if c.now.counted.is_some() {
            self.spend(c.now.time, c.now.used)?;
            self.set_block_word(block, cb::UNCOUNTED, 0)?;
        }
        self.set_run(block, next.run)?;
        self.begins(next.me.head, next.time)?;
        self.lenders_follow(next.time, core)?;
        self.set_count(block, next.counted)?;
        self.set_block_word(block, cb::SINCE, self.time)?;
        hw.unload_registers(&self.mem, core, Some(c.now.me.head));
        hw.load_registers(&self.mem, core, next.me.head);
        self.set_registers(block, Some(next.run.thread))?;
        hw.load_root(&self.mem, core, Some((next.space, next.top)));
        next.me.head.set_message(&mut self.mem, Some(message))?;
        hw.deliver(&self.mem, core, next.me.head, Ok(badge));
        next.me.head.set_message(&mut self.mem, None)?;
        self.turn = None;
        self.waited = None;
        self.entry = self.entry.checked_add(1).ok_or(Fault::BadAddress(0))?;
        let ends = match next.counted {
            Some(_) => Some(
                self.time
                    .saturating_add(self.sched_load(next.time, sched::LEFT)?),
            ),
            None => None,
        };
        let want = match (self.timer_of(core)?, ends) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let want = match want {
            Some(at) => at.checked_add(1).ok_or(Fault::Corrupt(block))?,
            None => 0,
        };
        self.arm(core, block, want, hw)?;
        // A server that goes on with its reserve in between keeps its
        // deadline where the reserve is, which may be another core
        // (review finding C-FW-4).
        self.tell_keeper(c.now.me.head, core, hw)
    }
}
