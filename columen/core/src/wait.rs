//! Waiting at an endpoint: calls, receives, replies, and the
//! capabilities a message carries (kernel spec §6.1; the model's
//! `wait.rs` and `ipc.rs`; design decision C-D5).
//!
//! The rules are the model's and are written out there. What is the
//! kernel's own:
//!
//! - **The queue is a list.** An endpoint names the first and the last
//!   thread waiting and says which kind they are; it never has callers
//!   and receivers at once, since each arrival serves or sends away
//!   the other kind until none is left. Each thread names the one
//!   before and the one after it, so that taking a thread out, from
//!   anywhere, is one step. Every link is checked against its other
//!   end when it is followed.
//! - **A wait is words in the thread.** What a waiting thread named it
//!   named by address from its root CNode, and the addresses are kept
//!   and followed again at the meeting. The root is kept by header and
//!   birth stamp; a thread whose root slot is emptied or set again
//!   stops waiting in that step, so at a meeting the thread's root
//!   slot still names that CNode, or the kernel's memory is not what
//!   the kernel wrote.
//! - **A message's capabilities are checked, then moved.** The model
//!   tries the transfer on a copy of everything and keeps the copy if
//!   every item went through. Here one pass only reads, with every
//!   check that copying or moving each item makes, and a second only
//!   writes. No item's check depends on what an earlier item did,
//!   because no slot is named twice, by either side or by both, and
//!   with one exception: two copies of capabilities to one object are
//!   counted together. The second pass makes and destroys no object,
//!   and cannot be refused.
//!
//! Not here: notifications, timeouts, the words of a message (they
//! are copied by the trap path, which comes with the hardware layer).

use crate::addr::Reach;
use crate::clock::FOREVER;
use crate::handle::{CapWord, Header, SlotAt};
use crate::kernel::{has, Halt, Kernel, Progress, SlotName, Stop};
use crate::layout::thread;
use crate::mem::{Fault, Mem};
use crate::object::Waiting;
use columen_abi::{Error, ObjectType, Rights, SlotAddr};

/// How many capabilities one message carries at most.
pub const MAX_MESSAGE_CAPS: usize = 3;

/// How many words of a message travel in registers
/// ([`columen_abi::REGISTER_WORDS`]): all a message has until a
/// thread has a buffer for more.
pub const MESSAGE_WORDS: usize = 6;
const _: () = assert!(MESSAGE_WORDS == 6 && columen_abi::REGISTER_WORDS == 6);
/// The words of a message buffer: one frame of the smallest size.
const BUFFER_WORDS: u64 = 1 << (columen_abi::MIN_FRAME_BITS - 3);
const _: () = assert!(
    BUFFER_WORDS == 512 && columen_abi::MAX_MESSAGE_WORDS - columen_abi::REGISTER_WORDS == 234
);

/// A message's words: its header as the sender had it, which the
/// kernel does not read, and the words that travel in registers.
/// The capabilities of a message are not here: they are named to the
/// call that sends them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Message {
    /// The header ([`columen_abi::MessageInfo`]), bit 63 clear.
    pub info: u64,
    /// The words.
    pub words: [u64; MESSAGE_WORDS],
}

impl Message {
    /// What a receive that a notification's bits ended is answered
    /// with (kernel spec §6.3a): the kernel's mark and no word.
    pub const NOTIFIED: Self = Self {
        info: columen_abi::NOTIFIED,
        words: [0; MESSAGE_WORDS],
    };
}

/// What the sender does with a capability it puts in a message.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Give {
    /// Give it away: it leaves the sender's slot.
    Move,
    /// Keep it and give a copy with at most these rights, never the
    /// owner's right.
    Copy(Rights),
}

/// A set of object kinds.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Kinds(u64);

/// A kind's number is its bit; the set is kept in this many bits of a
/// thread's word.
const KIND_BITS: u32 = 56;

impl Kinds {
    /// No kind.
    pub const NONE: Kinds = Kinds(0);
    /// Every kind.
    pub const ALL: Kinds = Kinds((1 << KIND_BITS) - 1);

    const fn bit(kind: ObjectType) -> u64 {
        let n = u32::from_le_bytes([kind.raw(), 0, 0, 0]);
        if n >= KIND_BITS {
            return 0;
        }
        match 1u64.checked_shl(n) {
            Some(bit) => bit,
            None => 0,
        }
    }

    /// This set and `kind`.
    #[must_use]
    pub const fn with(self, kind: ObjectType) -> Kinds {
        Kinds(self.0 | Kinds::bit(kind))
    }

    /// This set without `kind`.
    #[must_use]
    pub const fn without(self, kind: ObjectType) -> Kinds {
        Kinds(self.0 & !Kinds::bit(kind))
    }

    /// Whether `kind` is in the set.
    #[must_use]
    pub const fn contains(self, kind: ObjectType) -> bool {
        self.0 & Kinds::bit(kind) != 0
    }
}

/// What a receiver accepts of the capabilities in a message. It is
/// part of the receive, like the slots: the sender has no say in it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Accept {
    /// Capabilities given away. Without this only copies arrive, and a
    /// copy is never the sender's last hold on anything.
    pub moved: bool,
    /// Capabilities with the owner's right, whose deletion takes back
    /// everything made through them, at the deleter's cost.
    pub owner: bool,
    /// The kinds of object.
    pub kinds: Kinds,
}

impl Accept {
    /// Whatever is sent.
    pub const ANY: Accept = Accept {
        moved: true,
        owner: true,
        kinds: Kinds::ALL,
    };
    /// Copies only, and neither a CNode nor an endpoint: what a server
    /// takes from clients it does not trust. Those are the two kinds
    /// whose last capability costs its deleter a step for everything
    /// in the object, and a copy can become the last.
    pub const COPIES: Accept = Accept {
        moved: false,
        owner: false,
        kinds: Kinds::ALL
            .without(ObjectType::CNode)
            .without(ObjectType::Endpoint),
    };

    fn takes(self, rights: Rights, kind: ObjectType, give: Give) -> bool {
        let moved = give == Give::Move;
        (self.moved || !moved)
            && (self.owner || !moved || !has(rights, Rights::REVOKE))
            && self.kinds.contains(kind)
    }
}

/// How an answer went (review finding C-K4-1).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Answered {
    /// The caller has the answer and every capability sent with it.
    Whole,
    /// The caller could not take the capabilities as it is now. It was
    /// let go with the reason as its answer; the capabilities are
    /// where they were.
    WithoutCapabilities,
    /// There was no caller: its call had ended. Never what
    /// [`Kernel::reply`] answers, which refuses such an answer with
    /// `ReplyUsed`; it is what a `ReplyRecv` makes of that refusal
    /// (review findings C-L-6, C-IPC-8).
    Nobody,
}

impl Answered {
    /// What a status word says of an answer that went so, beside how
    /// the receive after it ended.
    #[must_use]
    pub const fn marks(self) -> u64 {
        match self {
            Answered::Whole => columen_abi::REPLIED,
            Answered::WithoutCapabilities => columen_abi::REPLIED | columen_abi::CAPS_KEPT,
            Answered::Nobody => columen_abi::ANSWER_LOST,
        }
    }
}

type Items = [Option<(SlotName, Give)>; MAX_MESSAGE_CAPS];
type Slots = [Option<SlotName>; MAX_MESSAGE_CAPS];

/// What a waiting thread named, as it named it: addresses from its
/// root CNode.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Names {
    /// Its root CNode when it began to wait: the address of the
    /// header, and the birth stamp.
    pub root: (u64, u64),
    /// Its endpoint capability. Meaningless once a call is delivered.
    pub via: SlotAddr,
    /// Receiving: its capability to the Reply object.
    pub by: SlotAddr,
    /// Calling: the capabilities offered, and what it does with each.
    pub items: [Option<(SlotAddr, Give)>; MAX_MESSAGE_CAPS],
    /// The slots it receives into.
    pub into: [Option<SlotAddr>; MAX_MESSAGE_CAPS],
    /// What it accepts.
    pub accept: Accept,
}

fn pack<T: Copy>(from: &[T]) -> [Option<T>; MAX_MESSAGE_CAPS] {
    let mut to = [None; MAX_MESSAGE_CAPS];
    for (place, item) in to.iter_mut().zip(from) {
        *place = Some(*item);
    }
    to
}

/// Whether a slot is named twice.
fn twice(slots: &Slots) -> bool {
    slots
        .iter()
        .enumerate()
        .any(|(i, a)| a.is_some() && slots.iter().skip(i.saturating_add(1)).any(|b| b == a))
}

fn nth(first: u64, i: usize) -> Option<u64> {
    first.checked_add(u64::try_from(i).ok()?)
}

impl<M: Mem> Kernel<M> {
    pub(crate) fn thread_load(&self, t: Header, n: u64) -> Result<u64, Fault> {
        self.mem.load(t.thread_word(&self.mem, n)?)
    }

    pub(crate) fn thread_store(&mut self, t: Header, n: u64, value: u64) -> Result<(), Fault> {
        let at = t.thread_word(&self.mem, n)?;
        self.mem.store(at, value)
    }

    /// What the thread named for the wait it is in. For a thread that
    /// is not waiting, nothing that means anything.
    ///
    /// # Errors
    /// `Corrupt` if `thread` is not a thread or the words are not what
    /// the kernel writes; `NoMemory`.
    pub fn wait_names(&self, t: Header) -> Result<Names, Fault> {
        let corrupt = Fault::Corrupt(t.at());
        let mut items = [None; MAX_MESSAGE_CAPS];
        let gives = self.thread_load(t, thread::WAIT_GIVES)?;
        let mut rest = gives;
        for (i, place) in items.iter_mut().enumerate() {
            let addr = self.thread_load(t, nth(thread::WAIT_ITEMS, i).ok_or(corrupt)?)?;
            let byte = rest & 0xff;
            rest = rest.checked_shr(thread::GIVE_BITS).ok_or(corrupt)?;
            let rights = u8::try_from(thread::GIVE_RIGHTS.get(byte))
                .ok()
                .and_then(Rights::from_raw)
                .ok_or(corrupt)?;
            *place = match (thread::GIVEN.get(byte), thread::GIVE_MOVE.get(byte)) {
                (0, 0) if byte == 0 && addr == 0 => None,
                (1, 1) if rights == Rights::NONE => Some((SlotAddr::from_raw(addr), Give::Move)),
                (1, 0) => Some((SlotAddr::from_raw(addr), Give::Copy(rights))),
                _ => return Err(corrupt),
            };
        }
        if rest != 0 {
            return Err(corrupt);
        }
        let accept = self.thread_load(t, thread::WAIT_ACCEPT)?;
        let named = thread::INTO_NAMED.get(accept);
        let mut into = [None; MAX_MESSAGE_CAPS];
        for (i, place) in into.iter_mut().enumerate() {
            let addr = self.thread_load(t, nth(thread::WAIT_INTO, i).ok_or(corrupt)?)?;
            let bit = u32::try_from(i).map_err(|_| corrupt)?;
            *place = match named.checked_shr(bit).ok_or(corrupt)? & 1 {
                0 if addr == 0 => None,
                1 => Some(SlotAddr::from_raw(addr)),
                _ => return Err(corrupt),
            };
        }
        Ok(Names {
            root: (
                self.thread_load(t, thread::WAIT_ROOT)?,
                self.thread_load(t, thread::WAIT_ROOT_BORN)?,
            ),
            via: SlotAddr::from_raw(self.thread_load(t, thread::WAIT_VIA)?),
            by: SlotAddr::from_raw(self.thread_load(t, thread::WAIT_BY)?),
            items,
            into,
            accept: Accept {
                moved: thread::ACCEPT_MOVED.get(accept) != 0,
                owner: thread::ACCEPT_OWNER.get(accept) != 0,
                kinds: Kinds(thread::ACCEPT_KINDS.get(accept)),
            },
        })
    }

    /// Write what the thread named. `via` and `by` are `None` for the
    /// names a delivered call keeps: where its answer's capabilities
    /// go, and what it accepts of them. A fault's report names
    /// nothing, and `root` is `None` for it.
    fn set_names(
        &mut self,
        t: Header,
        root: Option<Header>,
        caps: (Option<SlotAddr>, Option<SlotAddr>),
        items: &[Option<(SlotAddr, Give)>; MAX_MESSAGE_CAPS],
        taking: (&[Option<SlotAddr>; MAX_MESSAGE_CAPS], Accept),
    ) -> Result<(), Fault> {
        let corrupt = Fault::Corrupt(t.at());
        let (into, accept) = taking;
        let (root, born) = match root {
            Some(root) => (root.at().raw(), root.born(&self.mem)?),
            None => (0, 0),
        };
        self.thread_store(t, thread::WAIT_ROOT, root)?;
        self.thread_store(t, thread::WAIT_ROOT_BORN, born)?;
        self.thread_store(t, thread::WAIT_VIA, caps.0.map_or(0, SlotAddr::raw))?;
        self.thread_store(t, thread::WAIT_BY, caps.1.map_or(0, SlotAddr::raw))?;
        let mut gives = 0u64;
        for (i, item) in items.iter().enumerate().rev() {
            let byte = match item {
                None => Some(0),
                Some((_, Give::Move)) => thread::GIVEN
                    .set(0, 1)
                    .and_then(|b| thread::GIVE_MOVE.set(b, 1)),
                Some((_, Give::Copy(rights))) => thread::GIVEN
                    .set(0, 1)
                    .and_then(|b| thread::GIVE_RIGHTS.set(b, u64::from(rights.raw()))),
            };
            gives = gives
                .checked_shl(thread::GIVE_BITS)
                .zip(byte)
                .map(|(g, b)| g | b)
                .ok_or(corrupt)?;
            self.thread_store(
                t,
                nth(thread::WAIT_ITEMS, i).ok_or(corrupt)?,
                item.map_or(0, |(addr, _)| addr.raw()),
            )?;
        }
        self.thread_store(t, thread::WAIT_GIVES, gives)?;
        let mut named = 0u64;
        for (i, slot) in into.iter().enumerate() {
            let bit = u32::try_from(i)
                .ok()
                .and_then(|i| 1u64.checked_shl(i))
                .ok_or(corrupt)?;
            if slot.is_some() {
                named |= bit;
            }
            self.thread_store(
                t,
                nth(thread::WAIT_INTO, i).ok_or(corrupt)?,
                slot.map_or(0, SlotAddr::raw),
            )?;
        }
        let word = thread::INTO_NAMED
            .set(0, named)
            .and_then(|w| thread::ACCEPT_MOVED.set(w, u64::from(accept.moved)))
            .and_then(|w| thread::ACCEPT_OWNER.set(w, u64::from(accept.owner)))
            .and_then(|w| thread::ACCEPT_KINDS.set(w, accept.kinds.0))
            .ok_or(corrupt)?;
        self.thread_store(t, thread::WAIT_ACCEPT, word)
    }

    /// Write the one name a thread at a notification keeps: its
    /// capability to it.
    pub(crate) fn set_one_name(
        &mut self,
        t: Header,
        root: Header,
        at: SlotAddr,
    ) -> Result<(), Fault> {
        let none = Accept {
            moved: false,
            owner: false,
            kinds: Kinds::NONE,
        };
        self.set_names(
            t,
            Some(root),
            (Some(at), None),
            &[None; MAX_MESSAGE_CAPS],
            (&[None; MAX_MESSAGE_CAPS], none),
        )
    }

    /// The root CNode the names of a waiting caller start from: `None`
    /// for a thread whose fault is reported, which named nothing.
    fn caller_root(&self, t: Header, fault: bool) -> Result<Option<Header>, Fault> {
        if fault {
            Ok(None)
        } else {
            self.rooted(t).map(Some)
        }
    }

    /// The root CNode a waiting thread's names start from. It is the
    /// one in the thread's root slot: whatever empties that slot or
    /// fills it again ends the wait first.
    pub(crate) fn rooted(&self, t: Header) -> Result<Header, Fault> {
        let raw = self.thread_load(t, thread::WAIT_ROOT)?;
        let born = self.thread_load(t, thread::WAIT_ROOT_BORN)?;
        match Header::lookup(&self.mem, self.keys, raw, born)? {
            Some(root) if self.thread_root(t)? == Some(root) => Ok(root),
            _ => Err(Fault::Corrupt(t.at())),
        }
    }

    /// The thread that has waited longest at the endpoint, and whether
    /// it is a receiver. Checked at both ends: it names the endpoint,
    /// waits as the endpoint says its threads do, and has nothing
    /// before it.
    ///
    /// # Errors
    /// `Corrupt` if the ends disagree or `endpoint` is not an
    /// endpoint; `NotAnObject`, `NoMemory`.
    pub fn first_waiter(&self, endpoint: Header) -> Result<Option<(Header, bool)>, Fault> {
        let Some((first, _, receivers)) = endpoint.queue(&self.mem, self.keys)? else {
            return Ok(None);
        };
        let fits = match first.wait(&self.mem, self.keys)? {
            Some(Waiting::Calling(e)) => e == endpoint && !receivers,
            Some(Waiting::Receiving(e, _)) => e == endpoint && receivers,
            _ => false,
        };
        if !fits || first.queued_beside(&self.mem, self.keys, false)?.is_some() {
            return Err(Fault::Corrupt(endpoint.at()));
        }
        Ok(Some((first, receivers)))
    }

    /// Put the thread at the end of the endpoint's queue.
    fn enqueue(&mut self, endpoint: Header, t: Header, receivers: bool) -> Result<(), Fault> {
        let corrupt = Fault::Corrupt(endpoint.at());
        // The two words that link it here link a ready thread into
        // its core's queue. The thread that waits is the one that
        // made the call: it runs, and is in no such queue.
        if t.ready_on(&self.mem)?.is_some() {
            return Err(corrupt);
        }
        let ends = match endpoint.queue(&self.mem, self.keys)? {
            None => (t, None),
            // One kind at a time: the other kind is served or sent
            // away before anything joins.
            Some((_, _, kind)) if kind != receivers => return Err(corrupt),
            Some((first, last, _)) => {
                if last.queued_beside(&self.mem, self.keys, true)?.is_some() || last == t {
                    return Err(corrupt);
                }
                (first, Some(last))
            }
        };
        let (first, last) = ends;
        if let Some(last) = last {
            last.set_queued_beside(&mut self.mem, true, Some(t))?;
        }
        t.set_queued_beside(&mut self.mem, false, last)?;
        t.set_queued_beside(&mut self.mem, true, None)?;
        endpoint.set_queue(&mut self.mem, Some((first, t, receivers)))
    }

    /// Take the thread out of the endpoint's queue, wherever in it the
    /// thread is. Everything is read, and each link checked against
    /// its other end, before anything is written.
    fn dequeue(&mut self, endpoint: Header, t: Header) -> Result<(), Fault> {
        let corrupt = Fault::Corrupt(endpoint.at());
        let (first, last, kind) = endpoint.queue(&self.mem, self.keys)?.ok_or(corrupt)?;
        let before = t.queued_beside(&self.mem, self.keys, false)?;
        let after = t.queued_beside(&self.mem, self.keys, true)?;
        let ok_before = match before {
            Some(b) => b.queued_beside(&self.mem, self.keys, true)? == Some(t),
            None => first == t,
        };
        let ok_after = match after {
            Some(a) => a.queued_beside(&self.mem, self.keys, false)? == Some(t),
            None => last == t,
        };
        // And the ends are ends: nothing before the first, nothing
        // after the last.
        if !ok_before
            || !ok_after
            || first.queued_beside(&self.mem, self.keys, false)?.is_some()
            || last.queued_beside(&self.mem, self.keys, true)?.is_some()
        {
            return Err(corrupt);
        }
        let ends = match (
            before.map_or(after, |_| Some(first)),
            after.map_or(before, |_| Some(last)),
        ) {
            (Some(f), Some(l)) => Some((f, l, kind)),
            (None, None) => None,
            _ => return Err(corrupt),
        };
        if let Some(b) = before {
            b.set_queued_beside(&mut self.mem, true, after)?;
        }
        if let Some(a) = after {
            a.set_queued_beside(&mut self.mem, false, before)?;
        }
        t.set_queued_beside(&mut self.mem, false, None)?;
        t.set_queued_beside(&mut self.mem, true, None)?;
        endpoint.set_queue(&mut self.mem, ends)
    }

    /// The thread stops waiting: it leaves its queue, the Reply object
    /// that held it holds nothing, and its words say nothing. How the
    /// wait ended is for the caller to write.
    pub(crate) fn leave(&mut self, t: Header, wait: Waiting) -> Result<(), Fault> {
        self.leave_place(t, wait)?;
        self.timer_end(t)
    }

    /// The thread leaves where it waits, and its deadline stays: a
    /// caller that a receiver meets goes on waiting, for the answer,
    /// until the same count (kernel spec §8.1). Every other end of a
    /// wait is [`Kernel::leave`].
    fn leave_place(&mut self, t: Header, wait: Waiting) -> Result<(), Fault> {
        match wait {
            Waiting::Calling(endpoint) => self.dequeue(endpoint, t)?,
            Waiting::Receiving(endpoint, reply) => {
                self.stop_listening(t)?;
                self.dequeue(endpoint, t)?;
                reply.set_held(&mut self.mem, None)?;
            }
            Waiting::Answering(reply) => {
                reply.set_held(&mut self.mem, None)?;
                // Let go with no answer (an answer has cleared the
                // name first): the thread that took this caller is
                // given the hint to ask.
                if let Some(taker) = reply.taker(&self.mem)? {
                    reply.set_taker(&mut self.mem, None)?;
                    self.hint(taker)?;
                }
                // The time it lent comes back with it.
                self.unlend(reply, Some(t))?;
            }
            Waiting::Notified(notification) => notification.set_waiter(&mut self.mem, None)?,
        }
        t.set_wait(&mut self.mem, None)?;
        // What a caller was to send is not sent by a wait that ended
        // otherwise; a message delivered is written after this.
        t.set_message(&mut self.mem, None)?;
        for n in thread::WAIT_ROOT..=thread::WAIT_ACCEPT {
            self.thread_store(t, n, 0)?;
        }
        self.set_fault_wait(t, false)
    }

    /// A thread that waits to receive listens to no notification any
    /// more: the place it had there is free. Its receive goes on.
    pub(crate) fn stop_listening(&mut self, t: Header) -> Result<(), Fault> {
        if let Some(notification) = t.listens(&self.mem, self.keys)? {
            notification.set_waiter(&mut self.mem, None)?;
            t.set_listens(&mut self.mem, None)?;
        }
        Ok(())
    }

    /// The thread a notification holds as its one waiter, and the
    /// thread a Reply object holds. For checkers.
    ///
    /// # Errors
    /// As [`Header::waiter`] and [`Header::held`].
    pub fn waiter_of(&self, notification: Header) -> Result<Option<Header>, Fault> {
        notification.waiter(&self.mem, self.keys)
    }

    /// See [`Kernel::waiter_of`].
    ///
    /// # Errors
    /// As [`Header::held`].
    pub fn held_by(&self, reply: Header) -> Result<Option<Header>, Fault> {
        reply.held(&self.mem, self.keys)
    }

    /// The Reply object's meetings, its answers, and whether it
    /// holds a caller now.
    fn meetings(&self, reply: Header) -> Result<(u64, u64, bool), Fault> {
        let holds = match reply.held(&self.mem, self.keys)? {
            Some(t) => matches!(t.wait(&self.mem, self.keys)?, Some(Waiting::Answering(_))),
            None => false,
        };
        Ok((
            reply.counted(&self.mem, false)?,
            reply.counted(&self.mem, true)?,
            holds,
        ))
    }

    /// The call that asks a Reply object whether it holds a caller
    /// (kernel spec §6.2c): the number of the meeting that caller
    /// came by, counted from 1 for each Reply object, or 0 if it
    /// holds none. Needs the read right.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`.
    pub fn reply_meeting(&self, reply: SlotName) -> Result<u64, Stop> {
        let r = self.held(reply, ObjectType::Reply, Rights::READ)?.object;
        let (met, _, holds) = self.meetings(r)?;
        Ok(if holds { met } else { 0 })
    }

    /// The call that asks a Reply object how many callers it held
    /// and let go without an answer. Needs the read right.
    ///
    /// # Errors
    /// As [`Kernel::reply_meeting`].
    pub fn reply_lost(&self, reply: SlotName) -> Result<u64, Stop> {
        let r = self.held(reply, ObjectType::Reply, Rights::READ)?.object;
        let (met, answered, holds) = self.meetings(r)?;
        let lost = met
            .checked_sub(answered)
            .and_then(|n| n.checked_sub(u64::from(holds)))
            .ok_or(Fault::Corrupt(r.at()))?;
        Ok(lost)
    }

    /// The address of the notification the thread is bound to
    /// (kernel spec §6.3a).
    ///
    /// # Errors
    /// `NoMemory`.
    pub fn bound_of(&self, t: Header) -> Result<Option<SlotAddr>, Fault> {
        if thread::BOUND_SET.get(self.thread_load(t, thread::FAULTS)?) == 0 {
            return Ok(None);
        }
        Ok(Some(SlotAddr::from_raw(
            self.thread_load(t, thread::BOUND_AT)?,
        )))
    }

    /// Whether the thread's last receive was answered at once by the
    /// bits of its bound notification: its next receive meets a
    /// caller that waits before it takes bits again (kernel spec
    /// §6.3a).
    ///
    /// # Errors
    /// `NoMemory`.
    pub fn heard_last(&self, t: Header) -> Result<bool, Fault> {
        Ok(thread::HEARD.get(self.thread_load(t, thread::FAULTS)?) != 0)
    }

    /// How the answer of the thread's last `ReplyRecv` went, where it
    /// has yet to be told: `Whole` is nothing to tell.
    ///
    /// # Errors
    /// `Corrupt` if `t` is not a thread; `NoMemory`.
    pub fn untold_of(&self, t: Header) -> Result<Answered, Fault> {
        t.untold(&self.mem)
    }

    /// The answer the thread just made went as `answered` says and
    /// its receive follows: the thread is told with how that receive
    /// ends, by the hardware layer, when the core hands it the
    /// answer. `Whole` takes it back, for a receive that was refused
    /// at once, whose refusal the caller of this says it beside.
    ///
    /// # Errors
    /// `Corrupt` if `t` is not a thread; `NoMemory`.
    pub fn tell_later(&mut self, t: Header, answered: Answered) -> Result<(), Fault> {
        t.set_untold(&mut self.mem, answered)
    }

    fn set_heard(&mut self, t: Header, heard: bool) -> Result<(), Fault> {
        let word = self.thread_load(t, thread::FAULTS)?;
        let word = thread::HEARD
            .set(word, u64::from(heard))
            .ok_or(Fault::Corrupt(t.at()))?;
        self.thread_store(t, thread::FAULTS, word)
    }

    /// Answer a receive with the bits of the notification it listens
    /// to, if there are any: whether it did.
    fn hears_bits(&mut self, receiver: Header, listens: Option<Header>) -> Result<bool, Stop> {
        let Some(notification) = listens else {
            return Ok(false);
        };
        let bits = notification.signalled(&self.mem)?;
        if bits == 0 {
            return Ok(false);
        }
        notification.set_signalled(&mut self.mem, 0)?;
        receiver.set_answer(&mut self.mem, Some(Ok(bits)))?;
        receiver.set_message(&mut self.mem, Some(Message::NOTIFIED))?;
        self.set_heard(receiver, true)?;
        Ok(true)
    }

    pub(crate) fn bind_at(&mut self, t: Header, at: Option<SlotAddr>) -> Result<(), Fault> {
        let word = self.thread_load(t, thread::FAULTS)?;
        let word = thread::BOUND_SET
            .set(word, u64::from(at.is_some()))
            .ok_or(Fault::Corrupt(t.at()))?;
        self.thread_store(t, thread::FAULTS, word)?;
        self.thread_store(t, thread::BOUND_AT, at.map_or(0, SlotAddr::raw))
    }

    /// `Thread.BindNotification` (kernel spec §6.3a): from now on,
    /// while the thread waits to receive at an endpoint it also has
    /// the waiter's place at the notification this address from its
    /// root CNode leads to, and a signal there ends the receive;
    /// `None` for none. Needs the write right on the thread. Nothing
    /// is looked up now. A receive the thread waits in listens to no
    /// notification from this call on: the place it had is free, in
    /// this one step.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`.
    pub fn bind_notification(
        &mut self,
        thread: SlotName,
        at: Option<SlotAddr>,
    ) -> Result<(), Stop> {
        let t = self.written(thread, ObjectType::Thread)?.object;
        self.stop_listening(t)?;
        self.bind_at(t, at)?;
        Ok(())
    }

    /// The notification a receiver listens to, by the address it was
    /// bound with: the capability must be a notification's with the
    /// read right, and with no bits there its memory not being taken
    /// back and its one place not another thread's that can still be
    /// served.
    fn listens_at(&self, root: Header, addr: SlotAddr) -> Result<Header, Stop> {
        let (_, cap) = self.named_cap(self.resolve(root, addr, Reach::Use)?)?;
        if cap.kind != ObjectType::Notification {
            return Err(Error::WrongKind.into());
        }
        if !has(cap.rights, Rights::READ) {
            return Err(Error::NoRights.into());
        }
        let notification = cap.object;
        if notification.signalled(&self.mem)? == 0 {
            self.may_wait_at(notification)?;
            if let Some(other) = notification.waiter(&self.mem, self.keys)? {
                match self.waiter_fit(other, notification) {
                    Ok(()) => return Err(Error::AlreadyBound.into()),
                    Err(Stop::Refused(_)) => {}
                    Err(fault) => return Err(fault),
                }
            }
        }
        Ok(notification)
    }

    /// End the thread's wait, if it has one, from outside. One step.
    pub(crate) fn cancel_wait(&mut self, t: Header, why: Error) -> Result<(), Fault> {
        let Some(wait) = t.wait(&self.mem, self.keys)? else {
            return Ok(());
        };
        // A thread that waits for its fault to be heard made no
        // call: there is nothing to tell it, and it runs its
        // instruction again.
        let fault = self.fault_wait(t)?;
        self.leave(t, wait)?;
        t.set_answer(&mut self.mem, (!fault).then_some(Err(why)))?;
        self.requeue(t)
    }

    /// Whether the wait the thread is in is a fault's (kernel spec
    /// §4.3a).
    ///
    /// # Errors
    /// `NoMemory`.
    pub fn fault_wait(&self, t: Header) -> Result<bool, Fault> {
        Ok(thread::FAULT_WAIT.get(self.thread_load(t, thread::FAULTS)?) != 0)
    }

    fn set_fault_wait(&mut self, t: Header, on: bool) -> Result<(), Fault> {
        let word = self.thread_load(t, thread::FAULTS)?;
        let word = thread::FAULT_WAIT
            .set(word, u64::from(on))
            .ok_or(Fault::Corrupt(t.at()))?;
        self.thread_store(t, thread::FAULTS, word)
    }

    /// Whether the thread's faults are reported anywhere, and how many
    /// it has had.
    ///
    /// # Errors
    /// `Corrupt` if `t` is not a thread; `NoMemory`.
    pub fn faults_of(&self, t: Header) -> Result<(bool, u32), Fault> {
        let word = self.thread_load(t, thread::FAULTS)?;
        let heard = self.fault_cap(t)?.is_some();
        let count =
            u32::try_from(thread::FAULT_COUNT.get(word)).map_err(|_| Fault::Corrupt(t.at()))?;
        Ok((heard, count))
    }

    /// `Thread.ReadFaults` (kernel spec §4.3a): what
    /// [`Kernel::faults_of`] says of the thread named by the
    /// capability in `thread`. Needs the read right. This is how a
    /// fault that was reported nowhere is heard of at all.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`.
    pub fn read_faults(&self, thread: SlotName) -> Result<(bool, u32), Stop> {
        let t = self.held(thread, ObjectType::Thread, Rights::READ)?.object;
        Ok(self.faults_of(t)?)
    }

    /// The thread `thread`, which a core runs, has faulted (kernel
    /// spec §4.3a). With a fault endpoint that can be waited at it
    /// waits there as a caller does, with `message` as what it
    /// sends, until a handler answers; no end of that wait leaves it
    /// an answer. Without one it is stopped as `Suspend` stops a
    /// thread, and the message is dropped. Either way the fault
    /// is counted, and the count is the message's fifth word.
    /// `Preempted` means receivers that could not be served were
    /// sent away and the budget ran out: the thread is as it was,
    /// runs its instruction again and faults again.
    ///
    /// The message's header and first four words are the caller's
    /// (the kernel proper's entry code); it has at most six words
    /// and no capability.
    ///
    /// # Errors
    /// `NotConfigured` for a thread that cannot run, which no core
    /// runs; a `Fault`.
    pub fn faulted(
        &mut self,
        thread: Header,
        budget: u32,
        message: Message,
    ) -> Result<Progress, Stop> {
        self.may_block(thread)?;
        let (_, count) = self.faults_of(thread)?;
        let count = count.saturating_add(1);
        let mut message = message;
        if let Some(word) = message.words.get_mut(4) {
            *word = u64::from(count);
        }
        // It takes nothing of the answer.
        let accept = Accept {
            moved: false,
            owner: false,
            kinds: Kinds::NONE,
        };
        let sent = (FOREVER, Some(message));
        let heard = self.call_as(thread, None, &[], (&[], accept), budget, sent);
        match heard {
            Ok(Progress::Preempted) => return Ok(Progress::Preempted),
            Ok(Progress::Done) => {}
            // Nobody to hear of it: the thread stops.
            Err(Stop::Refused(_)) => {
                self.give_up(thread)?;
                thread.set_started(&mut self.mem, false)?;
                thread.set_answer(&mut self.mem, None)?;
                self.requeue(thread)?;
            }
            Err(fault) => return Err(fault),
        }
        let word = self.thread_load(thread, thread::FAULTS)?;
        let word = thread::FAULT_COUNT
            .set(word, u64::from(count))
            .ok_or(Fault::Corrupt(thread.at()))?;
        self.thread_store(thread, thread::FAULTS, word)?;
        Ok(Progress::Done)
    }

    /// The last capability to a Reply object is gone: the thread it
    /// held is let go, its call or receive failed.
    pub(crate) fn detach_reply(&mut self, reply: Header) -> Result<(), Fault> {
        match reply.held(&self.mem, self.keys)? {
            Some(t) => self.cancel_wait(t, Error::PeerGone),
            None => Ok(()),
        }
    }

    /// The capability in a named slot, if the slot is one and holds
    /// one that can be used.
    pub(crate) fn named_cap(&self, name: SlotName) -> Result<(SlotAt, CapWord), Stop> {
        let at = self.validate(name)?;
        let cap = self
            .cap(at)?
            .filter(|c| !c.zombie)
            .ok_or(Error::EmptySlot)?;
        Ok((at, cap))
    }

    /// The sender's side of a message through `endpoint`: its
    /// capability, given with its badge, must still name the endpoint
    /// and carry the rights. Returns the badge.
    fn sender(via: (u64, CapWord), endpoint: Header, carries: bool) -> Result<u64, Stop> {
        let (badge, cap) = via;
        if cap.kind != ObjectType::Endpoint {
            return Err(Error::WrongKind.into());
        }
        if cap.object != endpoint {
            return Err(Error::BadArgument.into());
        }
        if !has(cap.rights, Rights::WRITE) || (carries && !has(cap.rights, Rights::GRANT)) {
            return Err(Error::NoRights.into());
        }
        Ok(badge)
    }

    /// The endpoint capability a caller sends through, with its badge:
    /// at the address it named from its root CNode, or its own for a
    /// fault's report, which names neither.
    fn sends_through(
        &self,
        caller: Header,
        root: Option<Header>,
        via: Option<SlotAddr>,
    ) -> Result<(u64, CapWord), Stop> {
        match (root, via) {
            (Some(root), Some(via)) => {
                let (at, cap) = self.named_cap(self.resolve(root, via, Reach::Use)?)?;
                Ok((at.badge(&self.mem)?, cap))
            }
            (None, None) => Ok(self.fault_cap(caller)?.ok_or(Error::EmptySlot)?),
            _ => Err(Fault::Corrupt(caller.at()).into()),
        }
    }

    /// The slots a thread named to receive into, found again now: each
    /// reached with what placing a capability needs, empty, free of a
    /// revoke, and named once.
    fn receiving_slots(
        &self,
        root: Option<Header>,
        into: &[Option<SlotAddr>; MAX_MESSAGE_CAPS],
    ) -> Result<Slots, Stop> {
        let mut slots: Slots = [None; MAX_MESSAGE_CAPS];
        for (place, addr) in slots.iter_mut().zip(into) {
            let Some(addr) = addr else { continue };
            // Only a fault's report has no root, and it names no slot.
            let root = root.ok_or(Fault::BadAddress(addr.raw()))?;
            let slot = self.resolve(root, *addr, Reach::Place)?;
            self.validate(slot)?;
            *place = Some(slot);
        }
        if twice(&slots) {
            return Err(Error::BadArgument.into());
        }
        for slot in slots.iter().flatten() {
            if !self.validate(*slot)?.is_empty(&self.mem)? {
                return Err(Error::OccupiedSlot.into());
            }
            if self.blocked(slot.cnode)? {
                return Err(Error::RevokeInProgress.into());
            }
        }
        Ok(slots)
    }

    /// The caller's side of a meeting, found again now: its endpoint
    /// capability, and each capability it offers reached with what
    /// moving or copying it needs. Returns the badge and the slots.
    fn caller_fit(
        &self,
        caller: Header,
        (root, via): (Option<Header>, Option<SlotAddr>),
        endpoint: Header,
        items: &[Option<(SlotAddr, Give)>; MAX_MESSAGE_CAPS],
    ) -> Result<(u64, Items), Stop> {
        let via = self.sends_through(caller, root, via)?;
        let carries = items.iter().any(Option::is_some);
        let badge = Self::sender(via, endpoint, carries)?;
        let mut given: Items = [None; MAX_MESSAGE_CAPS];
        for (place, item) in given.iter_mut().zip(items) {
            let Some((addr, give)) = item else { continue };
            let root = root.ok_or(Fault::Corrupt(caller.at()))?;
            let slot = self.resolve_item(root, *addr, *give)?;
            *place = Some((slot, *give));
        }
        Ok((badge, given))
    }

    /// The slot a thread names for a capability it puts in a message,
    /// by an address from its root CNode: reached as a capability
    /// that is given away or as one that is copied must be. For the
    /// traps that send without waiting and that answer, whose slots
    /// are looked up as the trap is made.
    ///
    /// # Errors
    /// As [`Kernel::resolve`]; `NoRights` also where a capability to
    /// be given away is reached through a CNode capability without
    /// the owner's right.
    pub fn resolve_item(&self, root: Header, addr: SlotAddr, give: Give) -> Result<SlotName, Stop> {
        match give {
            Give::Move => self.resolve_removal(
                root,
                addr,
                Reach::Take,
                Reach::Take.needs().union(Reach::Own.needs()),
            ),
            Give::Copy(_) => self.resolve(root, addr, Reach::Use),
        }
    }

    /// Whether a waiting receiver can be handed a message now: its
    /// endpoint capability still names the endpoint with the read
    /// right, its Reply capability still names its Reply object with
    /// the write right, and the slots it named can be received into.
    /// Returns those slots, the Reply object and what it accepts.
    fn receiver_fit(
        &self,
        receiver: Header,
        endpoint: Header,
    ) -> Result<(Slots, Header, Accept), Stop> {
        let Some(Waiting::Receiving(_, reply)) = receiver.wait(&self.mem, self.keys)? else {
            return Err(Fault::Corrupt(receiver.at()).into());
        };
        let names = self.wait_names(receiver)?;
        let root = self.rooted(receiver)?;
        let (_, cap) = self.named_cap(self.resolve(root, names.via, Reach::Use)?)?;
        if cap.kind != ObjectType::Endpoint {
            return Err(Error::WrongKind.into());
        }
        if cap.object != endpoint {
            return Err(Error::BadArgument.into());
        }
        if !has(cap.rights, Rights::READ) {
            return Err(Error::NoRights.into());
        }
        let by = self.resolve(root, names.by, Reach::Use)?;
        if self.written(by, ObjectType::Reply)?.object != reply {
            return Err(Error::BadArgument.into());
        }
        let slots = self.receiving_slots(Some(root), &names.into)?;
        Ok((slots, reply, names.accept))
    }

    /// The receiver that has waited longest at the endpoint and can
    /// still be served. Those before it that cannot are taken out of
    /// the queue with their error, a unit of budget each.
    fn fit_receiver(
        &mut self,
        endpoint: Header,
        budget: &mut u32,
    ) -> Result<Option<(Header, Slots, Header, Accept)>, Halt> {
        // Each turn but the last takes a unit of the budget.
        loop {
            let Some((receiver, true)) = self.first_waiter(endpoint)? else {
                return Ok(None);
            };
            match self.receiver_fit(receiver, endpoint) {
                Ok((slots, reply, accept)) => return Ok(Some((receiver, slots, reply, accept))),
                Err(Stop::Refused(e)) => {
                    *budget = budget.checked_sub(1).ok_or(Halt::Preempted)?;
                    self.cancel_wait(receiver, e)?;
                }
                Err(fault) => return Err(fault.into()),
            }
        }
    }

    /// As [`Kernel::may_block`], for a receive: a thread that lacks
    /// nothing but time may wait to receive, for it is by waiting
    /// there that a passive server comes by time (kernel spec §6.2).
    /// It may be bound to no SchedContext or be on its reserve,
    /// whatever is left in that: the answer a server just gave may
    /// have cost it the time it ran on (review finding C-L-15).
    pub(crate) fn may_receive(&self, t: Header) -> Result<(), Stop> {
        let passive = t.kind(&self.mem)? == ObjectType::Thread
            && t.caps(&self.mem)? != 0
            && !t.is_dying(&self.mem)?
            && t.is_started(&self.mem)?
            && t.wait(&self.mem, self.keys)?.is_none()
            && (t.sched(&self.mem, self.keys)?.is_none() || self.on_reserve(t)?);
        if !(passive || self.can_run(t)?) || self.thread_space(t)?.is_none() {
            return Err(Error::NotConfigured.into());
        }
        Ok(())
    }

    pub(crate) fn may_block(&self, t: Header) -> Result<(), Stop> {
        if !self.can_run(t)? || self.thread_space(t)?.is_none() {
            return Err(Error::NotConfigured.into());
        }
        Ok(())
    }

    /// Nobody begins to wait at an endpoint whose memory is being
    /// taken back: every thread waiting there when it dies costs the
    /// revoker a step, and that number may only fall once the revoke
    /// has begun (review finding C50-4).
    pub(crate) fn may_wait_at(&self, endpoint: Header) -> Result<(), Stop> {
        match endpoint.parent(&self.mem, self.keys)? {
            Some(memory) if self.blocked(memory)? => Err(Error::RevokeInProgress.into()),
            _ => Ok(()),
        }
    }

    /// A message as a call may send it, and how many of its words
    /// are beyond the registers: its header is one the ABI allows,
    /// which also leaves bit 63 clear (the kernel's own mark in a
    /// thread object). The words in registers go to the receiving
    /// thread's registers with its answer
    /// ([`crate::Hardware::deliver`]); the rest are copied from the
    /// sender's message buffer into the receiver's where the two
    /// meet (kernel spec §6.1.3). The kernel reads none of them.
    fn sendable(message: Option<Message>) -> Result<(Option<Message>, u64), Stop> {
        let Some(m) = message else {
            return Ok((None, 0));
        };
        let info = columen_abi::MessageInfo::from_raw(m.info).ok_or(Error::BadArgument)?;
        let beyond = info.words().saturating_sub(columen_abi::REGISTER_WORDS);
        Ok((Some(m), u64::from(beyond)))
    }

    /// The words of a message beyond the registers, of a message as
    /// a thread object keeps it.
    fn beyond(message: Option<Message>) -> u64 {
        let words = message.map_or(0, |m| thread::MESSAGE_COUNT.get(m.info));
        words.saturating_sub(u64::from(columen_abi::REGISTER_WORDS))
    }

    /// Whether a thread can be handed a message with `beyond` words
    /// more than registers hold: only with a message buffer for
    /// them. Judged where the two meet, like the slots.
    fn takes_words(&self, thread: Header, beyond: u64) -> Result<(), Stop> {
        if beyond != 0 && self.thread_buffer(thread)?.is_none() {
            return Err(Error::NotAccepted.into());
        }
        Ok(())
    }

    /// Whether a thread has the buffer its message's `beyond` words
    /// are sent from.
    fn sends_words(&self, thread: Option<Header>, beyond: u64) -> Result<(), Stop> {
        let buffer = match thread {
            Some(t) => self.thread_buffer(t)?,
            None => None,
        };
        if beyond != 0 && buffer.is_none() {
            return Err(Error::NotConfigured.into());
        }
        Ok(())
    }

    /// Copy the first `beyond` words of one thread's message buffer
    /// into another's: each word read once and stored once, in one
    /// pass, and nothing read back. Both have a buffer: the caller
    /// has judged that. Two threads that share one frame as their
    /// buffer already have the words where they belong.
    fn copy_words(&mut self, from: Header, to: Header, beyond: u64) -> Result<(), Fault> {
        if beyond == 0 {
            return Ok(());
        }
        let source = self.thread_buffer(from)?.ok_or(Fault::Corrupt(from.at()))?;
        let target = self.thread_buffer(to)?.ok_or(Fault::Corrupt(to.at()))?;
        if source == target {
            return Ok(());
        }
        let (source, target) = (source.body(&self.mem)?, target.body(&self.mem)?);
        for n in 0..beyond.min(BUFFER_WORDS) {
            let word = self
                .mem
                .load(source.word(n).ok_or(Fault::Corrupt(source))?)?;
            self.mem
                .store(target.word(n).ok_or(Fault::Corrupt(target))?, word)?;
        }
        Ok(())
    }

    /// `Call` on an endpoint, by the thread `caller`: send the message
    /// with the capabilities in `items` and wait for the answer, whose
    /// capabilities go into `into` if they are what `accept` allows.
    /// Every slot is an address from the caller's root CNode, kept
    /// while the caller waits and followed again when a receiver meets
    /// it, and for the answer. If a receiver waits, the message is
    /// delivered now and the receiver's Reply object holds the caller;
    /// otherwise the caller joins the queue, its capabilities still in
    /// its slots. Either way the caller is waiting when this returns
    /// `Done`. Receivers that can no longer be served are sent away
    /// first, a unit of `budget` each; `Preempted` means the budget
    /// ran out at that, or the call met an error after sending some
    /// away, and the call is to be made again.
    ///
    /// # Errors
    /// `NotConfigured` if the caller cannot run or has no root CNode;
    /// the errors of [`Kernel::resolve`]; `EmptySlot`, `WrongKind`;
    /// `NoRights` without the write right on the endpoint capability,
    /// or the grant right when there are items; `BadArgument` for
    /// more than [`MAX_MESSAGE_CAPS`] items or a slot named twice;
    /// `OccupiedSlot` for a slot named for the answer that is not
    /// empty; `RevokeInProgress`; with a receiver waiting, every error
    /// of the transfer, in which case the receiver still waits. A
    /// refused call has changed nothing.
    pub fn call(
        &mut self,
        caller: Header,
        via: SlotAddr,
        items: &[(SlotAddr, Give)],
        into: &[SlotAddr],
        accept: Accept,
        budget: u32,
    ) -> Result<Progress, Stop> {
        self.call_until(caller, via, items, (into, accept), budget, (FOREVER, None))
    }

    /// [`Kernel::call`] with a deadline, a count of the time counter
    /// (kernel spec §8.1), for the whole call: the wait for a
    /// receiver and the wait for the answer. When the time has
    /// reached it and the timer of the caller's core is looked at
    /// the call ends with `TimedOut` wherever it stands: a queued
    /// caller leaves the queue with its capabilities its own, and
    /// one a server has met is let go by the Reply object, whose
    /// later answer finds nobody. [`FOREVER`] is no deadline.
    ///
    /// # Errors
    /// As `call`; `BadArgument` for nought (a call always waits:
    /// `Send` is the trap that does not), and for a deadline in a
    /// kernel that has no cores; `TimedOut`, with nothing changed,
    /// for a deadline that has passed.
    pub fn call_until(
        &mut self,
        caller: Header,
        via: SlotAddr,
        items: &[(SlotAddr, Give)],
        taking: (&[SlotAddr], Accept),
        budget: u32,
        sent: (u64, Option<Message>),
    ) -> Result<Progress, Stop> {
        let (until, message) = sent;
        // A program's header never has the kernel's bits.
        Self::sendable(message)?;
        self.call_as(caller, Some(via), items, taking, budget, (until, message))
    }

    /// A call, or (with `via` `None`) the report of a fault as one,
    /// through the thread's own capability to its fault endpoint: the
    /// same wait, marked so that no end of it gives the thread an
    /// answer.
    fn call_as(
        &mut self,
        caller: Header,
        via: Option<SlotAddr>,
        items: &[(SlotAddr, Give)],
        taking: (&[SlotAddr], Accept),
        budget: u32,
        sent: (u64, Option<Message>),
    ) -> Result<Progress, Stop> {
        let (into, accept) = taking;
        let (until, message) = sent;
        let fault = via.is_none();
        let beyond = Self::beyond(message);
        // The order of errors (kernel spec §6.1.2): the thread's own
        // state, then the capability it names, then the arguments.
        // A fault's report names nothing, and needs no root CNode.
        let root = match via {
            Some(_) => Some(self.thread_root(caller)?.ok_or(Error::NotConfigured)?),
            None => None,
        };
        self.sends_through(caller, root, via)?;
        if until == 0 {
            return Err(Error::BadArgument.into());
        }
        if items.len() > MAX_MESSAGE_CAPS {
            return Err(Error::BadArgument.into());
        }
        let (items, into) = (pack(items), pack(into));
        self.may_block(caller)?;
        self.sends_words(Some(caller), beyond)?;
        if until <= self.time {
            return Err(Error::TimedOut.into());
        }
        if until != FOREVER && self.cores.is_none() {
            return Err(Error::BadArgument.into());
        }
        let endpoint = self.sends_through(caller, root, via)?.1.object;
        let (badge, given) = self.caller_fit(caller, (root, via), endpoint, &items)?;
        self.receiving_slots(root, &into)?;
        self.may_wait_at(endpoint)?;
        let mut left = budget;
        let found = match self.fit_receiver(endpoint, &mut left) {
            Ok(found) => found,
            Err(Halt::Preempted) => return Ok(Progress::Preempted),
            Err(Halt::Stop(stop)) => return Err(stop),
        };
        // An error leaves everything as it was. A call that has sent
        // receivers away has changed something, so it reports that
        // work and meets its error when it is made again.
        let sent = left != budget;
        let Some((receiver, theirs, reply, they)) = found else {
            // The model stamps the caller's place in line here, after
            // every check. The list needs no stamp; the clocks stay
            // equal.
            self.stamp()?;
            // A thread that waits cannot be relied on to finish a
            // revoke.
            self.give_up(caller)?;
            self.enqueue(endpoint, caller, false)?;
            caller.set_wait(&mut self.mem, Some(Waiting::Calling(endpoint)))?;
            self.set_names(caller, root, (via, None), &items, (&into, accept))?;
            caller.set_answer(&mut self.mem, None)?;
            // What it sends waits with it.
            caller.set_message(&mut self.mem, message)?;
            self.set_fault_wait(caller, fault)?;
            self.timer_begin(caller, until)?;
            return Ok(Progress::Done);
        };
        match self
            .lend_fit(caller, receiver)
            .and_then(|()| self.takes_words(receiver, beyond))
            .and_then(|()| self.hand_over(given, theirs, they))
        {
            Err(Stop::Refused(_)) if sent => return Ok(Progress::Preempted),
            done => done?,
        }
        self.copy_words(caller, receiver, beyond)?;
        self.leave(receiver, Waiting::Receiving(endpoint, reply))?;
        receiver.set_answer(&mut self.mem, Some(Ok(badge)))?;
        receiver.set_message(&mut self.mem, message)?;
        self.give_up(caller)?;
        caller.set_message(&mut self.mem, None)?;
        self.held_for_answer((caller, receiver), reply, root, &into, accept)?;
        // A receiver with no time of its own runs on the caller's
        // (kernel spec §6.2).
        self.lend(caller, receiver, reply)?;
        self.requeue(receiver)?;
        self.set_fault_wait(caller, fault)?;
        self.timer_begin(caller, until)?;
        Ok(Progress::Done)
    }

    /// The hint that says "ask now" (kernel spec §6.2d): one more in
    /// the hint word of the message buffer the thread has now. The
    /// buffer is found now, through the thread's own slot: a frame
    /// remembered from the meeting may be another cell's memory by
    /// this time (review finding C-IPC-7). A thread that is gone, or
    /// another object at its address, or a thread with no buffer,
    /// gets no hint. One store of one word.
    fn hint(&mut self, (at, born): (u64, u64)) -> Result<(), Fault> {
        let Some(t) = Header::lookup(&self.mem, self.keys, at, born)? else {
            return Ok(());
        };
        if t.kind(&self.mem)? != ObjectType::Thread {
            return Ok(());
        }
        let Some(frame) = self.thread_buffer(t)? else {
            return Ok(());
        };
        let word = frame
            .body(&self.mem)?
            .word(u64::from(columen_abi::buffer::HINT))
            .ok_or(Fault::Corrupt(frame.at()))?;
        let n = self.mem.load(word)?;
        self.mem.store(word, n.wrapping_add(1))
    }

    /// The thread that took the caller a Reply object holds. For
    /// checkers.
    ///
    /// # Errors
    /// As [`Header::taker`].
    pub fn taker_of(&self, reply: Header) -> Result<Option<(u64, u64)>, Fault> {
        reply.taker(&self.mem)
    }

    /// The caller's message is delivered: the Reply object holds it
    /// until the answer, and it keeps where the answer's capabilities
    /// go.
    fn held_for_answer(
        &mut self,
        (caller, receiver): (Header, Header),
        reply: Header,
        root: Option<Header>,
        into: &[Option<SlotAddr>; MAX_MESSAGE_CAPS],
        accept: Accept,
    ) -> Result<(), Stop> {
        reply.set_held(&mut self.mem, Some(caller))?;
        reply.count_one(&mut self.mem, false)?;
        // Who took it, for the hint if it leaves unanswered.
        let taker = self.stamped(receiver)?;
        reply.set_taker(&mut self.mem, Some(taker))?;
        caller.set_wait(&mut self.mem, Some(Waiting::Answering(reply)))?;
        self.set_names(
            caller,
            root,
            (None, None),
            &[None; MAX_MESSAGE_CAPS],
            (into, accept),
        )?;
        caller.set_answer(&mut self.mem, None)?;
        Ok(())
    }

    /// `Recv` on an endpoint, by the thread `receiver`, with the Reply
    /// object named by the capability at `reply`: take the message of
    /// the caller that has waited longest, or wait for one. Callers
    /// that cannot be served any more are returned their error on the
    /// way, a unit of `budget` each; `Preempted` means it ran out and
    /// the receive is to be made again. When this returns `Done`,
    /// either the receiver has a message (its answer is the badge, and
    /// the Reply object holds the caller) or it is waiting.
    ///
    /// # Errors
    /// `NotConfigured` if the receiver cannot run or has no root
    /// CNode; the errors of [`Kernel::resolve`]; `EmptySlot`,
    /// `WrongKind`; `NoRights` without the read right on the endpoint
    /// capability or the write right on the Reply capability;
    /// `ReplyUsed` if the Reply object holds a thread; `BadArgument`
    /// for a slot named twice; `OccupiedSlot` for a slot to receive
    /// into that is not empty; `RevokeInProgress`.
    pub fn recv(
        &mut self,
        receiver: Header,
        at: SlotAddr,
        reply: SlotAddr,
        into: &[SlotAddr],
        accept: Accept,
        budget: u32,
    ) -> Result<Progress, Stop> {
        self.recv_until(receiver, (at, reply), (into, accept), budget, FOREVER)
    }

    /// [`Kernel::recv`] with a deadline, a count of the time counter
    /// (kernel spec §8.1). A caller that waits is met whatever the
    /// deadline. With none there, nought does not wait (`NotReady`),
    /// [`FOREVER`] waits for good, and any other count ends the wait
    /// with `TimedOut` once the time has reached it and the timer of
    /// the receiver's core is looked at: the Reply object is free
    /// again.
    ///
    /// # Errors
    /// As `recv`; `NotReady` for nought with no caller to meet;
    /// `TimedOut` for a deadline that has passed; `BadArgument` for a
    /// deadline in a kernel that has no cores. All three after the
    /// callers that could not be served were sent away, as a receive
    /// that waits does.
    pub fn recv_until(
        &mut self,
        receiver: Header,
        caps: (SlotAddr, SlotAddr),
        taking: (&[SlotAddr], Accept),
        budget: u32,
        deadline: u64,
    ) -> Result<Progress, Stop> {
        let ((at, reply), (into, accept)) = (caps, taking);
        // A receive sends nothing.
        let root = self.thread_root(receiver)?.ok_or(Error::NotConfigured)?;
        let into = pack(into);
        self.may_receive(receiver)?;
        let (_, rcap) = self.named_cap(self.resolve(root, at, Reach::Use)?)?;
        if rcap.kind != ObjectType::Endpoint {
            return Err(Error::WrongKind.into());
        }
        if !has(rcap.rights, Rights::READ) {
            return Err(Error::NoRights.into());
        }
        let held = self
            .written(self.resolve(root, reply, Reach::Use)?, ObjectType::Reply)?
            .object;
        if held.held(&self.mem, self.keys)?.is_some() {
            return Err(Error::ReplyUsed.into());
        }
        let slots = self.receiving_slots(Some(root), &into)?;
        let endpoint = rcap.object;
        self.may_wait_at(endpoint)?;
        // The notification the receiver also listens to (kernel spec
        // §6.3a) is found by its address now. Bits that are there
        // are the answer before any caller, under the kernel's mark
        // in the header, and nothing else changes; but not twice
        // running: after such an answer a caller that waits is met
        // first, so whoever may signal cannot keep the callers out
        // (review finding C-N-3). The flag stands through a
        // receive that is preempted, which so looks at the callers
        // again.
        let listens = match self.bound_of(receiver)? {
            Some(addr) => Some(self.listens_at(root, addr)?),
            None => None,
        };
        if !self.heard_last(receiver)? && self.hears_bits(receiver, listens)? {
            return Ok(Progress::Done);
        }
        let mut left = budget;
        // Each turn but the last takes a unit of the budget.
        while let Some((caller, false)) = self.first_waiter(endpoint)? {
            let names = self.wait_names(caller)?;
            let fault = self.fault_wait(caller)?;
            let theirs = self.caller_root(caller, fault)?;
            let via = (!fault).then_some(names.via);
            // What the caller sends waits in its thread object, and
            // the words beyond the registers in its buffer. A caller
            // that lost its buffer has nothing to send them from; a
            // receiver without one cannot take them. Either way the
            // caller has the error and the receiver looks on.
            let message = caller.message(&self.mem)?;
            let beyond = Self::beyond(message);
            let met = match self.caller_fit(caller, (theirs, via), endpoint, &names.items) {
                Ok((badge, given)) => self
                    .sends_words(Some(caller), beyond)
                    .and_then(|()| self.lend_fit(caller, receiver))
                    .and_then(|()| self.takes_words(receiver, beyond))
                    .and_then(|()| self.hand_over(given, slots, accept))
                    .map(|()| badge),
                Err(stop) => Err(stop),
            };
            match met {
                Ok(badge) => {
                    // What the caller sends goes over with the
                    // capabilities, and is the caller's no longer.
                    // (`leave_place` clears the caller's.)
                    self.copy_words(caller, receiver, beyond)?;
                    receiver.set_message(&mut self.mem, message)?;
                    self.leave_place(caller, Waiting::Calling(endpoint))?;
                    let met = (caller, receiver);
                    self.held_for_answer(met, held, theirs, &names.into, names.accept)?;
                    self.lend(caller, receiver, held)?;
                    self.set_fault_wait(caller, fault)?;
                    receiver.set_answer(&mut self.mem, Some(Ok(badge)))?;
                    self.set_heard(receiver, false)?;
                    return Ok(Progress::Done);
                }
                Err(Stop::Refused(e)) => {
                    let Some(rest) = left.checked_sub(1) else {
                        return Ok(Progress::Preempted);
                    };
                    left = rest;
                    self.cancel_wait(caller, e)?;
                }
                Err(fault) => return Err(fault),
            }
        }
        // Nobody to meet: the bits that waited their turn answer.
        if self.hears_bits(receiver, listens)? {
            return Ok(Progress::Done);
        }
        // An error only when nothing has changed (kernel spec §6.1.2):
        // a receive that sent callers away and would now be refused
        // is preempted instead, and made again meets the refusal.
        // A receive that only asks does not wait, nor one whose time
        // has come.
        let refused = if deadline == 0 {
            Some(Error::NotReady)
        } else if deadline <= self.time {
            Some(Error::TimedOut)
        } else if deadline != FOREVER && self.cores.is_none() {
            Some(Error::BadArgument)
        } else {
            None
        };
        if let Some(e) = refused {
            return if left == budget {
                Err(e.into())
            } else {
                Ok(Progress::Preempted)
            };
        }
        // The waiter's place at the notification: whoever has it and
        // can no longer be served is sent away now, as a thread that
        // comes to wait there would send it (review finding C-N-1).
        if let Some(notification) = listens {
            if let Some(other) = notification.waiter(&self.mem, self.keys)? {
                match self.waiter_fit(other, notification) {
                    Ok(()) => return Err(Fault::Corrupt(notification.at()).into()),
                    Err(Stop::Refused(why)) => self.cancel_wait(other, why)?,
                    Err(fault) => return Err(fault),
                }
            }
        }
        self.give_up(receiver)?;
        // A thread that waits to receive has no need of its reserve.
        self.reserve_rests(receiver)?;
        // As for a caller: the model's place in line.
        self.stamp()?;
        self.enqueue(endpoint, receiver, true)?;
        held.set_held(&mut self.mem, Some(receiver))?;
        receiver.set_wait(&mut self.mem, Some(Waiting::Receiving(endpoint, held)))?;
        if let Some(notification) = listens {
            notification.set_waiter(&mut self.mem, Some(receiver))?;
            receiver.set_listens(&mut self.mem, Some(notification))?;
        }
        self.set_names(
            receiver,
            Some(root),
            (Some(at), Some(reply)),
            &[None; MAX_MESSAGE_CAPS],
            (&into, accept),
        )?;
        receiver.set_answer(&mut self.mem, None)?;
        self.set_heard(receiver, false)?;
        self.timer_begin(receiver, deadline)?;
        Ok(Progress::Done)
    }

    /// Answer the call a Reply object holds, with the capabilities in
    /// `items`, and let the caller go. The caller's slots for them are
    /// found again now, by the addresses it gave. The Reply capability
    /// is the right to answer: no endpoint and no grant right.
    ///
    /// What the caller cannot take is the caller's loss, never the
    /// server's wait (review finding C-K4-1): if the slots it named
    /// cannot be received into now, or it does not accept what is
    /// offered, no capability moves, the caller is let go with that
    /// error as its answer, and the server is told
    /// [`Answered::WithoutCapabilities`]. The Reply object is free
    /// either way.
    ///
    /// # Errors
    /// The server's own, with nothing changed and the caller still
    /// held: `InvalidSlot`, `EmptySlot`, `WrongKind`; `NoRights`
    /// without the write right on the Reply capability; `BadArgument`
    /// for more than [`MAX_MESSAGE_CAPS`] items or one named twice;
    /// `ReplyUsed` if the Reply object holds no caller; and what
    /// copying or giving away its items is refused for.
    pub fn reply(
        &mut self,
        reply: SlotName,
        items: &[(SlotName, Give)],
        message: Option<Message>,
        from: Option<Header>,
    ) -> Result<Answered, Stop> {
        let (message, beyond) = Self::sendable(message)?;
        let held = self.written(reply, ObjectType::Reply)?.object;
        if items.len() > MAX_MESSAGE_CAPS {
            return Err(Error::BadArgument.into());
        }
        let Some(caller) = held.held(&self.mem, self.keys)? else {
            return Err(Error::ReplyUsed.into());
        };
        // A receiver waiting with it is not a caller to answer.
        if caller.wait(&self.mem, self.keys)? != Some(Waiting::Answering(held)) {
            return Err(Error::ReplyUsed.into());
        }
        self.sends_words(from, beyond)?;
        // The answer to a fault only lets the thread go on: it takes
        // no word and no capability of it (kernel spec §4.3a).
        let fault = self.fault_wait(caller)?;
        // A caller that cannot take the words takes nothing.
        let mut answer = match self.takes_words(caller, if fault { 0 } else { beyond }) {
            Ok(()) => Ok(0),
            Err(Stop::Refused(e)) => Err(e),
            Err(fault) => return Err(fault),
        };
        let fits = answer.is_ok();
        if !items.is_empty() {
            // The server's items first: each is there, none twice.
            let mut offered = [None; MAX_MESSAGE_CAPS];
            for (place, (src, give)) in offered.iter_mut().zip(items) {
                if items.iter().filter(|(s, _)| s == src).count() > 1 {
                    return Err(Error::BadArgument.into());
                }
                let (_, cap) = self.named_cap(*src)?;
                *place = Some((cap, *give));
            }
            // Then the caller's side, as it is now.
            let names = self.wait_names(caller)?;
            let root = self.caller_root(caller, fault)?;
            let taken = self.receiving_slots(root, &names.into).and_then(|slots| {
                for (item, dst) in offered.iter().zip(slots.iter()) {
                    let Some((cap, give)) = *item else { continue };
                    if !names.accept.takes(cap.rights, cap.kind, give) {
                        return Err(Error::NotAccepted.into());
                    }
                    if dst.is_none() {
                        return Err(Error::OccupiedSlot.into());
                    }
                }
                Ok(slots)
            });
            match taken {
                _ if !fits => {}
                Ok(slots) => self.hand_over(pack(items), slots, names.accept)?,
                Err(Stop::Refused(e)) => answer = Err(e),
                Err(fault) => return Err(fault),
            }
        }
        if let (Ok(_), Some(server), false) = (answer, from, fault) {
            self.copy_words(server, caller, beyond)?;
        }
        // Answered: no hint is owed for this caller.
        held.set_taker(&mut self.mem, None)?;
        self.leave(caller, Waiting::Answering(held))?;
        held.count_one(&mut self.mem, true)?;
        caller.set_answer(&mut self.mem, (!fault).then_some(answer))?;
        // The answer's words go with an answer that is whole: a
        // caller let go with an error has the error and no more.
        let whole = answer.is_ok() && !fault;
        caller.set_message(&mut self.mem, message.filter(|_| whole))?;
        self.requeue(caller)?;
        Ok(match answer {
            Ok(_) => Answered::Whole,
            Err(_) => Answered::WithoutCapabilities,
        })
    }

    /// The `Send` trap: deliver a message to a receiver that is
    /// already waiting, or not at all. The receiver's Reply object is
    /// not used. Budget and `Preempted` as for [`Kernel::call`].
    ///
    /// # Errors
    /// The sender's errors of [`Kernel::call`]; `NotReady` if no
    /// receiver that can be served waits; every error of the transfer.
    pub fn send_now(
        &mut self,
        via: SlotName,
        items: &[(SlotName, Give)],
        budget: u32,
        sent: (Option<Message>, Option<Header>),
    ) -> Result<Progress, Stop> {
        let (message, from) = sent;
        let (message, beyond) = Self::sendable(message)?;
        if items.len() > MAX_MESSAGE_CAPS {
            return Err(Error::BadArgument.into());
        }
        let (at, cap) = self.named_cap(via)?;
        let endpoint = cap.object;
        let badge = Self::sender((at.badge(&self.mem)?, cap), endpoint, !items.is_empty())?;
        self.sends_words(from, beyond)?;
        let mut left = budget;
        let found = match self.fit_receiver(endpoint, &mut left) {
            Ok(found) => found,
            Err(Halt::Preempted) => return Ok(Progress::Preempted),
            Err(Halt::Stop(stop)) => return Err(stop),
        };
        // As for a call: an error only when nothing has changed.
        let sent = left != budget;
        let Some((receiver, into, reply, accept)) = found else {
            return if sent {
                Ok(Progress::Preempted)
            } else {
                Err(Error::NotReady.into())
            };
        };
        match self
            .takes_words(receiver, beyond)
            .and_then(|()| self.hand_over(pack(items), into, accept))
        {
            Err(Stop::Refused(_)) if sent => return Ok(Progress::Preempted),
            done => done?,
        }
        if let Some(sender) = from {
            self.copy_words(sender, receiver, beyond)?;
        }
        self.leave(receiver, Waiting::Receiving(endpoint, reply))?;
        receiver.set_answer(&mut self.mem, Some(Ok(badge)))?;
        receiver.set_message(&mut self.mem, message)?;
        self.requeue(receiver)?;
        Ok(Progress::Done)
    }

    /// The transfer itself, once the two sides are known to be allowed
    /// to meet: all of `items` into `into`, or nothing.
    fn hand_over(&mut self, items: Items, into: Slots, accept: Accept) -> Result<(), Stop> {
        // No slot twice, on either side.
        let mut sources: Slots = [None; MAX_MESSAGE_CAPS];
        for (place, item) in sources.iter_mut().zip(items.iter()) {
            *place = item.map(|(slot, _)| slot);
        }
        if twice(&sources) || twice(&into) {
            return Err(Error::BadArgument.into());
        }
        let Some(mark) = sources.iter().flatten().next().map(|s| s.cnode.at()) else {
            return Ok(());
        };
        // Nor one slot by both sides: what the sender empties is not
        // received into, and nothing received is sent on by a later
        // item.
        if sources
            .iter()
            .flatten()
            .any(|s| into.iter().flatten().any(|d| d == s))
        {
            return Err(Error::BadArgument.into());
        }
        // What the receiver accepts, and that the slots it named are
        // empty.
        for (item, dst) in items.iter().zip(into.iter()) {
            let Some((src, give)) = *item else { continue };
            let (_, cap) = self.named_cap(src)?;
            if !accept.takes(cap.rights, cap.kind, give) {
                return Err(Error::NotAccepted.into());
            }
            let dst = dst.ok_or(Error::OccupiedSlot)?;
            if !self.validate(dst)?.is_empty(&self.mem)? {
                return Err(Error::OccupiedSlot.into());
            }
        }
        // First pass: every check that copying or moving each item
        // makes, in the items' order, and nothing written. What each
        // copy adds to a count is added up per object, so that the
        // last of several copies of capabilities to one object is
        // checked against the count the others will have left. The
        // capabilities to the frames of one device untyped object are
        // counted on that object, apart from the capabilities to it.
        let mut counted: [Option<(Header, bool)>; MAX_MESSAGE_CAPS] = [None; MAX_MESSAGE_CAPS];
        for (i, (item, dst)) in items.iter().zip(into.iter()).enumerate() {
            let Some((src, give)) = *item else { continue };
            let dst = dst.ok_or(Error::OccupiedSlot)?;
            match give {
                Give::Copy(_) => {
                    let d = self.validate(dst)?;
                    // Read without the count first, to know the object.
                    let (_, cap) = self.named_cap(src)?;
                    let key = (cap.object, cap.device.is_some());
                    let more = counted.iter().flatten().filter(|k| **k == key).count();
                    let more = u32::try_from(more).map_err(|_| Fault::Corrupt(d.at()))?;
                    self.derivable(src, d, dst.cnode, None, None, more)?;
                    if let Some(place) = counted.get_mut(i) {
                        *place = Some(key);
                    }
                }
                Give::Move => self.givable(src, dst)?,
            }
        }
        // Second pass: nothing below is refused, and nothing is made
        // or destroyed: no slot is emptied but by moving what is in
        // it, which the count kept while a call wants to know would
        // show.
        let counting = self.emptied.replace(0);
        for (item, dst) in items.iter().zip(into.iter()) {
            let Some((src, give)) = *item else { continue };
            let dst = dst.ok_or(Fault::Corrupt(mark))?;
            let done = match give {
                Give::Copy(mask) => self.copy(src, dst, mask),
                Give::Move => self.give_away(src, dst),
            };
            match done {
                Ok(()) => {}
                Err(Stop::Refused(_)) => return Err(Fault::Corrupt(mark).into()),
                Err(fault) => return Err(fault),
            }
        }
        if core::mem::replace(&mut self.emptied, counting) != Some(0) {
            return Err(Fault::Corrupt(mark).into());
        }
        Ok(())
    }

    /// Everything that can refuse giving a capability away to another
    /// cell's slot. Reads only.
    fn givable(&self, src: SlotName, dst: SlotName) -> Result<(), Stop> {
        let (s, cap) = self.named_cap(src)?;
        // As for a copy: only its owner passes the unbound grant on.
        if cap.kind == ObjectType::ExecGrant
            && s.grant(&self.mem)?.is_none()
            && !has(cap.rights, Rights::REVOKE)
        {
            return Err(Error::NoRights.into());
        }
        // A table that is installed stays with whoever installed it.
        if cap.kind == ObjectType::PageTable && self.table_place(cap.object)?.is_some() {
            return Err(Error::AlreadyMapped.into());
        }
        self.movable(src, dst).map(|_| ())
    }

    /// Move a capability to another cell's slot: unmapped, and with
    /// nothing mapped through it. Dropping a mapping whose other end
    /// an earlier item already dropped does nothing.
    fn give_away(&mut self, src: SlotName, dst: SlotName) -> Result<(), Stop> {
        let s = self.validate(src)?;
        if s.mapping(&self.mem)?.is_none() {
            if let Some(frame) = s.peer(&self.mem, self.keys)? {
                self.drop_mapping(frame)?;
            }
        }
        self.drop_mapping(s)?;
        self.move_cap(src, dst)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::arithmetic_side_effects)]
mod tests {
    use super::{Accept, Give};
    use crate::check::Keys;
    use crate::handle::Header;
    use crate::kernel::{Boot, Kernel, Progress, SlotName, Stop};
    use crate::layout::thread;
    use crate::mem::{ArrayMem, Fault, Mem, Phys};
    use crate::object::Waiting;
    use columen_abi::{Error, ObjectType, Rights, SlotAddr};

    const BASE: u64 = 0x10_0000;
    const KEYS: Keys = Keys::new(0x2468_ace0_1357_9bdf, 0x1122_3344_5566_7788);
    type M = ArrayMem<4400>;

    const T1: u32 = 3;
    const T2: u32 = 4;
    const SPACE: u32 = 7;
    const ENDPOINT: u32 = 8;
    const REPLY: u32 = 9;
    /// A second CNode: slots to receive into, and a second Reply.
    const BOX: u32 = 10;
    const ENDPOINT_AGAIN: u32 = 11;

    struct World {
        k: Kernel<M>,
        root: Header,
    }

    impl World {
        fn name(&self, index: u32) -> SlotName {
            SlotName {
                cnode: self.root,
                index,
            }
        }

        fn object(&self, index: u32) -> Header {
            let at = self.k.slot(self.name(index)).unwrap();
            self.k.cap(at).unwrap().unwrap().object
        }
    }

    fn boxed(index: u32) -> SlotAddr {
        SlotAddr::within(BOX, index).unwrap()
    }

    /// Two threads that can run, whose root CNode is the boot CNode,
    /// an endpoint with two capabilities to it, and two Reply objects.
    fn world() -> World {
        let at = |offset: u64| Phys::new(BASE + offset).unwrap();
        let boot = Boot {
            root_header: at(0x8800),
            root_body: at(0x8000),
            root_slot_bits: 4,
            untyped_header: at(0x8840),
            untyped_base: at(0),
            untyped_bits: 15,
            controls: None,
            sched_control: Some(at(0x8880)),
            devices: &[],
            cores: None,
            kernel_half: None,
            irq_control: None,
            published: None,
            groups: None,
            owned: &[],
            more: &[],
        };
        let control = boot.sched_control_index();
        assert!(control > ENDPOINT_AGAIN);
        let (k, root) = Kernel::boot(M::new(at(0), 0x5a5a_5a5a_5a5a_5a5a), KEYS, boot).unwrap();
        let mut w = World { k, root };
        let untyped = w.name(crate::kernel::BOOT_UNTYPED_INDEX);
        for (kind, bits, index) in [
            (ObjectType::Thread, 0, T1),
            (ObjectType::Thread, 0, T2),
            (ObjectType::SchedContext, 0, 5),
            (ObjectType::SchedContext, 0, 6),
            (ObjectType::AddressSpace, 0, SPACE),
            (ObjectType::Endpoint, 0, ENDPOINT),
            (ObjectType::Reply, 0, REPLY),
            (ObjectType::CNode, 2, BOX),
        ] {
            let dst = w.name(index);
            w.k.retype(untyped, kind, bits, &[dst]).unwrap();
        }
        let second = SlotName {
            cnode: w.object(BOX),
            index: 3,
        };
        w.k.retype(untyped, ObjectType::Reply, 0, &[second])
            .unwrap();
        let (from, to) = (w.name(ENDPOINT), w.name(ENDPOINT_AGAIN));
        w.k.copy(from, to, Rights::ALL).unwrap();
        for (t, sched) in [(T1, 5), (T2, 6)] {
            let (t, sched) = (w.name(t), w.name(sched));
            w.k.set_space(t, w.name(SPACE)).unwrap();
            let own = w.name(crate::kernel::ROOT_CNODE_INDEX);
            assert_eq!(w.k.set_root(t, own, 5), Ok(Progress::Done));
            w.k.bind_sched(t, sched).unwrap();
            w.k.configure_sched(w.name(control), sched, true).unwrap();
            w.k.resume(t).unwrap();
        }
        w
    }

    /// The count of capabilities to one object is checked for all of a
    /// message's copies together, before any is made: with room for
    /// one more capability and two copies in the message, the second
    /// would be refused after the first was made, and nothing can be
    /// undone then.
    #[test]
    fn copies_of_one_object_in_one_message_are_counted_together() {
        let mut w = world();
        let (t1, t2, ep) = (w.object(T1), w.object(T2), w.object(ENDPOINT));
        let here = SlotAddr::root;
        let into = [boxed(1), boxed(2)];
        assert_eq!(
            w.k.recv(t1, here(ENDPOINT), here(REPLY), &into, Accept::ANY, 5),
            Ok(Progress::Done)
        );
        let all = Give::Copy(Rights::ALL);
        let items = [(here(ENDPOINT), all), (here(ENDPOINT_AGAIN), all)];
        assert_eq!(ep.caps(&w.k.mem), Ok(2));
        ep.set_caps(&mut w.k.mem, u32::MAX - 1).unwrap();
        let before = w.k.clone();
        assert_eq!(
            w.k.call(t2, here(ENDPOINT), &items, &[], Accept::ANY, 5),
            Err(Stop::Refused(Error::NoMemory))
        );
        assert!(w.k == before, "a refused call changed something");
        // One of them alone fits, and so do two with room for two.
        ep.set_caps(&mut w.k.mem, u32::MAX - 2).unwrap();
        assert_eq!(
            w.k.call(t2, here(ENDPOINT), &items, &[], Accept::ANY, 5),
            Ok(Progress::Done)
        );
        assert_eq!(ep.caps(&w.k.mem), Ok(u32::MAX));
        let held = w.object(REPLY);
        assert_eq!(t2.wait(&w.k.mem, KEYS), Ok(Some(Waiting::Answering(held))));
        assert_eq!(t1.answer(&w.k.mem), Ok(Some(Ok(0))));
        assert_eq!(t1.wait(&w.k.mem, KEYS), Ok(None));
    }

    /// A queue is two ends in the endpoint and two links in each
    /// thread, and a Reply object and the thread it holds name each
    /// other. Each is followed only if its other end agrees.
    #[test]
    fn a_queue_and_a_reply_are_believed_only_if_both_ends_say_so() {
        let mut w = world();
        let (t1, t2, ep) = (w.object(T1), w.object(T2), w.object(ENDPOINT));
        let here = SlotAddr::root;
        for (t, reply) in [(t1, here(REPLY)), (t2, boxed(3))] {
            assert_eq!(
                w.k.recv(t, here(ENDPOINT), reply, &[], Accept::ANY, 5),
                Ok(Progress::Done)
            );
        }
        let held = w.object(REPLY);
        assert_eq!(ep.queue(&w.k.mem, KEYS), Ok(Some((t1, t2, true))));
        assert_eq!(w.k.first_waiter(ep), Ok(Some((t1, true))));
        assert_eq!(w.k.can_run(t1), Ok(false));
        let good = w.k.clone();
        let corrupt = |at: Header| Fault::Corrupt(at.at());

        // The second thread says nothing is before it: taking it out
        // finds that the first names it and it does not name the first.
        t2.set_queued_beside(&mut w.k.mem, false, None).unwrap();
        assert_eq!(w.k.cancel_wait(t2, Error::Cancelled), Err(corrupt(ep)));
        w.k = good.clone();
        // The endpoint says the first thread is also the last.
        ep.set_queue(&mut w.k.mem, Some((t1, t1, true))).unwrap();
        assert_eq!(w.k.cancel_wait(t2, Error::Cancelled), Err(corrupt(ep)));
        assert_eq!(w.k.cancel_wait(t1, Error::Cancelled), Err(corrupt(ep)));
        w.k = good.clone();
        // The endpoint says its threads are callers.
        ep.set_queue(&mut w.k.mem, Some((t1, t2, false))).unwrap();
        assert_eq!(w.k.first_waiter(ep), Err(corrupt(ep)));
        w.k = good.clone();
        // The Reply object names the other thread: neither end is
        // followed.
        held.set_held(&mut w.k.mem, Some(t2)).unwrap();
        assert_eq!(t1.wait(&w.k.mem, KEYS), Err(corrupt(t1)));
        assert_eq!(held.held(&w.k.mem, KEYS), Err(corrupt(held)));
        w.k = good.clone();
        // How a wait ended is one of three things.
        let word = t1.thread_word(&w.k.mem, thread::ANSWER).unwrap();
        w.k.mem.store(word, 3).unwrap();
        assert_eq!(t1.answer(&w.k.mem), Err(corrupt(t1)));
        w.k = good.clone();
        // The root kept with the wait is another live CNode than the
        // one in the thread's root slot: the names are not followed
        // from either, and the thread is met by nobody.
        let other = w.object(BOX);
        let born = other.born(&w.k.mem).unwrap();
        w.k.thread_store(t1, thread::WAIT_ROOT, other.at().raw())
            .unwrap();
        w.k.thread_store(t1, thread::WAIT_ROOT_BORN, born).unwrap();
        assert_eq!(
            w.k.send_now(w.name(ENDPOINT), &[], 5, (None, None)),
            Err(Stop::Fault(corrupt(t1)))
        );
        w.k = good.clone();
        // The last thread of a queue says another comes after it:
        // nobody joins behind it.
        assert_eq!(w.k.cancel_wait(t2, Error::Cancelled), Ok(()));
        t1.set_queued_beside(&mut w.k.mem, true, Some(t2)).unwrap();
        assert_eq!(
            w.k.recv(t2, here(ENDPOINT), boxed(3), &[], Accept::ANY, 5),
            Err(Stop::Fault(corrupt(ep)))
        );
        w.k = good;
        // Untouched, the first thread leaves and the second is first.
        assert_eq!(w.k.cancel_wait(t1, Error::Cancelled), Ok(()));
        assert_eq!(ep.queue(&w.k.mem, KEYS), Ok(Some((t2, t2, true))));
        assert_eq!(held.held(&w.k.mem, KEYS), Ok(None));
        assert_eq!(t1.answer(&w.k.mem), Ok(Some(Err(Error::Cancelled))));
        assert_eq!(w.k.can_run(t1), Ok(true));
    }
}
