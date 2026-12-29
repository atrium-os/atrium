//! Waiting at an endpoint: calls, receives and replies (kernel spec
//! §6.1, §6.1.2).
//!
//! - **Nothing is in flight.** A caller that finds no receiver waits in
//!   the endpoint's queue with its message still its own: the
//!   capabilities it offered stay in its slots. The transfer of §6.1.1
//!   is made when a receiver meets it, against the state as it is then,
//!   so a capability taken from the caller while it waited is not
//!   delivered, and one whose endpoint capability was taken is not
//!   served: its call returns the error. There is no place where a
//!   capability is in nobody's slot, so nothing for a revoke to miss.
//! - **A receiver is judged at the meeting too.** Its endpoint
//!   capability must still be there with the read right, and the slots
//!   it named still empty and free to place into. A receiver that fails
//!   this is taken out of the queue with the error, and the caller goes
//!   on to the next: the right to receive goes when the capability goes,
//!   like every other authority (review finding C44-1, and C7-1 and
//!   C39-2 before it), and one broken receiver does not stall the
//!   endpoint for every caller (C44-2). Only what is wrong on the
//!   caller's side fails the call. Its capability to the Reply object
//!   is judged with the rest: a receiver that can no longer answer is
//!   handed no call (C45-1).
//! - **A wait keeps names, not slots.** What a waiting thread named, to
//!   send or to receive into, is an address from its root CNode, and is
//!   followed again when the transfer is made, with what moving,
//!   copying or placing needs on the way. A CNode capability taken from
//!   the thread while it waited takes with it what the thread could
//!   reach through it (C45-2).
//! - **Sending the unservable away is paid for and preemptible.** Each
//!   waiter a call, send or receive takes out of the queue costs one
//!   unit of its budget; when that runs out the call returns
//!   `Preempted` with what it did done, to be made again (C44-3).
//! - **A call is answered through a Reply object** the receiver brought.
//!   From the meeting until the answer the Reply holds the caller. The
//!   answer may carry capabilities, into slots the caller named with its
//!   call and under what the caller said it accepts; it needs no
//!   endpoint and no grant right, the Reply is the right to answer.
//! - **Every wait ends in bounded work for whoever ends it.** A thread
//!   that is suspended or destroyed leaves its queue or its Reply in one
//!   step. A Reply that is destroyed lets go of the one thread it holds.
//!   An endpoint that loses its last capability with threads waiting is
//!   destroyed like a CNode: the capability stays as a zombie, nobody
//!   new can wait there, and each step of the delete or revoke that
//!   began it wakes one waiter. The deleter pays a step per waiter, as
//!   it pays a step per slot of a CNode; nobody else pays anything.
//! - **A receive that finds callers nobody can serve** (their endpoint
//!   capability gone, their capabilities not accepted) returns each its
//!   error, one step each, and goes on to the next.
//! - **A waiting thread has no revoke in progress**: blocking gives it
//!   up, as suspending does.

use core::cmp::Reverse;

use crate::clock::FOREVER;
use crate::ipc::{Accept, Give, Items, Slots, MAX_MESSAGE_CAPS};
use crate::state::{Cap, Error, Kind, ObjId, Progress, Rights, SlotRef, State};
use crate::{Reach, SlotAddr};

/// A slot as a thread names it: an address from its root CNode (kernel
/// spec §4.2). A wait keeps the names, not the slots they led to, and
/// follows them again when the wait ends in a transfer.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Named {
    /// The root CNode the address starts from.
    pub root: ObjId,
    /// When that CNode was made. An object's place is used again once
    /// it is gone, and an address kept across a wait must not lead into
    /// whatever CNode sits there by then (review finding C46-1).
    pub born: u64,
    /// The address.
    pub addr: SlotAddr,
}

pub(crate) type NamedItems = [Option<(Named, Give)>; MAX_MESSAGE_CAPS];
pub(crate) type NamedSlots = [Option<Named>; MAX_MESSAGE_CAPS];

/// How an answer went (review finding C-K4-1).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Answered {
    /// The caller has the answer and every capability sent with it.
    Whole,
    /// The caller could not take the capabilities as it is now. It was
    /// let go with the reason as its answer; the capabilities are
    /// where they were.
    WithoutCapabilities,
    /// There was no caller. Never what a reply answers, which is
    /// refused with `ReplyUsed`; it is what a `ReplyRecv` makes of
    /// that refusal (review findings C-L-6, C-IPC-8).
    Nobody,
}

/// What a thread is blocked in.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Wait {
    /// In a call, queued at the endpoint: no receiver has met it yet.
    Calling {
        /// The endpoint, and when it was made.
        ep: (ObjId, u64),
        /// Its place in the queue: of one level, earlier is served
        /// first.
        since: u64,
        /// The caller's endpoint capability; `None` for the thread's
        /// own, through which its faults are reported.
        via: Option<Named>,
        /// The capabilities offered, still in the caller's slots.
        items: NamedItems,
        /// Where the caller takes capabilities that come with the answer.
        into: NamedSlots,
        /// What it accepts of them.
        accept: Accept,
        /// Whether its message has more words than registers hold,
        /// which are in its message buffer until it is met.
        long: bool,
        /// Whether this is no call but a fault the kernel reports
        /// (kernel spec §4.3a): the thread made no trap, and whatever
        /// ends the wait leaves it no answer.
        fault: bool,
    },
    /// In a receive, with no caller yet.
    Receiving {
        /// The endpoint, and when it was made.
        ep: (ObjId, u64),
        /// Its place among the receivers.
        since: u64,
        /// The receiver's endpoint capability.
        at: Named,
        /// Its capability to the Reply object.
        by: Named,
        /// The Reply object that will hold the caller.
        reply: (ObjId, u64),
        /// Where the receiver takes capabilities.
        into: NamedSlots,
        /// What it accepts.
        accept: Accept,
        /// The notification it listens to meanwhile, which holds it
        /// as its one waiter (kernel spec §6.3a).
        also: Option<(ObjId, u64)>,
    },
    /// In a call, delivered: held by the receiver's Reply object.
    Answering {
        /// The Reply object.
        reply: (ObjId, u64),
        /// As in `Calling`.
        into: NamedSlots,
        /// As in `Calling`.
        accept: Accept,
        /// As in `Calling`.
        fault: bool,
    },
    /// At a notification with no bits, for the next signal.
    Notified {
        /// The notification, and when it was made. It holds the thread.
        notification: (ObjId, u64),
        /// The waiter's capability to it.
        at: Named,
    },
}

pub(crate) fn pack_items(items: &[(SlotRef, Give)]) -> Result<Items, Error> {
    if items.len() > MAX_MESSAGE_CAPS {
        return Err(Error::BadArgument);
    }
    let mut given: Items = [None; MAX_MESSAGE_CAPS];
    for (place, item) in given.iter_mut().zip(items) {
        *place = Some(*item);
    }
    Ok(given)
}

/// Slots named beyond what a message can carry are of no interest.
pub(crate) fn pack_slots(into: &[SlotRef]) -> Slots {
    let mut slots: Slots = [None; MAX_MESSAGE_CAPS];
    for (place, slot) in slots.iter_mut().zip(into) {
        *place = Some(*slot);
    }
    slots
}

const fn own(index: u16) -> SlotAddr {
    SlotAddr { via: None, index }
}

impl<const OBJS: usize, const CN: usize> State<OBJS, CN> {
    /// What the thread is blocked in, if anything.
    #[must_use]
    pub fn wait_of(&self, thread: ObjId) -> Option<Wait> {
        self.objs.get(usize::from(thread.0)).and_then(|t| t.wait)
    }

    /// How the thread's last wait ended: the badge of a message received
    /// (0 for an answer), or why the wait was ended for it.
    #[must_use]
    pub fn answer(&self, thread: ObjId) -> Option<Result<u64, Error>> {
        self.objs.get(usize::from(thread.0)).and_then(|t| t.answer)
    }

    /// The thread a Reply object holds: a receiver waiting with it, or a
    /// caller to be answered.
    #[must_use]
    pub fn held_by(&self, reply: ObjId) -> Option<ObjId> {
        self.objs
            .get(usize::from(reply.0))
            .and_then(|r| r.holds)
            .map(|(t, _)| t)
    }

    /// The Reply object has come to hold a caller: its meetings are
    /// one more.
    fn met(&mut self, reply: ObjId) -> Result<(), Error> {
        let r = self.obj_mut(reply)?;
        r.met = r.met.checked_add(1).ok_or(Error::Internal)?;
        Ok(())
    }

    /// The Reply object holds a caller that this thread took in its
    /// receive.
    fn taken_by(&mut self, reply: ObjId, receiver: ObjId) -> Result<(), Error> {
        let born = self.obj(receiver)?.born;
        self.obj_mut(reply)?.taker = Some((receiver, born));
        Ok(())
    }

    /// A caller the thread took was let go with no answer: the hint
    /// word of the message buffer the thread has now is one more
    /// (kernel spec §6.2d). The buffer is looked for now: not the
    /// frame the thread had at the meeting (review finding C-IPC-7).
    /// A thread that is gone, or has no buffer, gets no hint.
    fn hint(&mut self, taker: Option<(ObjId, u64)>) -> Result<(), Error> {
        let Some((thread, born)) = taker else {
            return Ok(());
        };
        let t = self.obj(thread)?;
        if t.kind != Some(Kind::Thread) || t.born != born {
            return Ok(());
        }
        if let Some(frame) = self.thread_buffer(thread) {
            let f = self.obj_mut(frame)?;
            f.hinted = f.hinted.wrapping_add(1);
        }
        Ok(())
    }

    /// How many times the hint word of the message buffer this frame
    /// is has been counted up. For checkers.
    #[must_use]
    pub fn hinted(&self, frame: ObjId) -> u64 {
        self.objs.get(usize::from(frame.0)).map_or(0, |f| f.hinted)
    }

    /// The thread that took the caller a Reply object holds. For
    /// checkers.
    #[must_use]
    pub fn taker_of(&self, reply: ObjId) -> Option<ObjId> {
        self.objs
            .get(usize::from(reply.0))
            .and_then(|r| r.taker)
            .map(|(t, _)| t)
    }

    /// The Reply object's count of meetings, of answers, and whether
    /// it holds a caller now.
    fn meetings(&self, reply: ObjId) -> Result<(u64, u64, bool), Error> {
        let r = self.obj(reply)?;
        let holds = match r.holds {
            Some((t, _)) => matches!(self.obj(t)?.wait, Some(Wait::Answering { .. })),
            None => false,
        };
        Ok((r.met, r.answered, holds))
    }

    /// The call that asks a Reply object whether it holds a caller
    /// (kernel spec §6.2c): the number of the meeting that caller
    /// came by, counted from 1 for each Reply object, or 0 if it
    /// holds none. Needs READ.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`.
    pub fn reply_meeting(&self, reply: SlotRef) -> Result<u64, Error> {
        let (met, _, holds) = self.meetings(self.read_reply(reply)?)?;
        Ok(if holds { met } else { 0 })
    }

    /// The call that asks a Reply object how many callers it held
    /// and let go without an answer. Needs READ.
    ///
    /// # Errors
    /// As [`State::reply_meeting`].
    pub fn reply_lost(&self, reply: SlotRef) -> Result<u64, Error> {
        let (met, answered, holds) = self.meetings(self.read_reply(reply)?)?;
        met.checked_sub(answered)
            .and_then(|n| n.checked_sub(u64::from(holds)))
            .ok_or(Error::Internal)
    }

    fn read_reply(&self, reply: SlotRef) -> Result<ObjId, Error> {
        let cap = self.cap(reply)?.ok_or(Error::EmptySlot)?;
        if cap.kind != Kind::Reply {
            return Err(Error::WrongKind);
        }
        if !cap.rights.contains(Rights::READ) {
            return Err(Error::NoRights);
        }
        Ok(cap.obj)
    }

    /// A Reply object's meetings and answers. For checkers.
    #[must_use]
    pub fn met_of(&self, reply: ObjId) -> Option<(u64, u64)> {
        let r = self.objs.get(usize::from(reply.0))?;
        (r.kind == Some(Kind::Reply)).then_some((r.met, r.answered))
    }

    /// How many threads wait at the endpoint, callers and receivers.
    #[must_use]
    pub fn waiters(&self, endpoint: ObjId) -> usize {
        let Some(born) = self.objs.get(usize::from(endpoint.0)).map(|o| o.born) else {
            return 0;
        };
        self.objs
            .iter()
            .filter(|t| match t.wait {
                Some(Wait::Calling { ep, .. } | Wait::Receiving { ep, .. }) => {
                    ep == (endpoint, born)
                }
                _ => false,
            })
            .count()
    }

    /// The thread to be served first at the endpoint, a receiver or a
    /// caller: of those of the highest level, whoever has waited
    /// longest (kernel spec §8.3). The level is the one it has now.
    fn first_waiter(&self, endpoint: (ObjId, u64), receiver: bool) -> Result<Option<ObjId>, Error> {
        let mut best: Option<((Reverse<u8>, u64), usize)> = None;
        for (i, t) in self.objs.iter().enumerate() {
            let since = match t.wait {
                Some(Wait::Calling { ep, since, .. }) if !receiver && ep == endpoint => since,
                Some(Wait::Receiving { ep, since, .. }) if receiver && ep == endpoint => since,
                _ => continue,
            };
            let place = (Reverse(t.level), since);
            if best.is_none_or(|(p, _)| place < p) {
                best = Some((place, i));
            }
        }
        match best {
            None => Ok(None),
            Some((_, i)) => Ok(Some(ObjId(u16::try_from(i).map_err(|_| Error::Internal)?))),
        }
    }

    /// Any thread waiting at the endpoint, for its destruction.
    pub(crate) fn any_waiter(&self, endpoint: ObjId) -> Result<Option<ObjId>, Error> {
        let at = (endpoint, self.obj(endpoint)?.born);
        match self.first_waiter(at, true)? {
            Some(t) => Ok(Some(t)),
            None => self.first_waiter(at, false),
        }
    }

    /// End the thread's wait, if it has one, from outside: it leaves its
    /// queue, and a Reply object that held it holds nothing. One step.
    pub(crate) fn cancel_wait(&mut self, thread: ObjId, why: Error) -> Result<(), Error> {
        self.end_wait(thread, Err(why))
    }

    /// A thread that waits to receive listens to no notification any
    /// more: the place it had there is free. Its receive goes on.
    pub(crate) fn stop_listening(&mut self, thread: ObjId) -> Result<(), Error> {
        let t = *self.obj(thread)?;
        let Some(Wait::Receiving {
            ep,
            since,
            at,
            by,
            reply,
            into,
            accept,
            also: Some(notification),
        }) = t.wait
        else {
            return Ok(());
        };
        let n = self.obj_mut(notification.0)?;
        if n.kind != Some(Kind::Notification)
            || n.born != notification.1
            || n.holds != Some((thread, t.born))
        {
            return Err(Error::Internal);
        }
        n.holds = None;
        self.obj_mut(thread)?.wait = Some(Wait::Receiving {
            ep,
            since,
            at,
            by,
            reply,
            into,
            accept,
            also: None,
        });
        Ok(())
    }

    /// The thread's wait ends with this answer: what held it lets it
    /// go, and it may run. A fault's wait has no answer whatever is
    /// given.
    pub(crate) fn end_wait(
        &mut self,
        thread: ObjId,
        answer: Result<u64, Error>,
    ) -> Result<(), Error> {
        let Some(wait) = self.obj(thread)?.wait else {
            return Ok(());
        };
        self.stop_listening(thread)?;
        if let Wait::Receiving { reply, .. } | Wait::Answering { reply, .. } = wait {
            let born = self.obj(thread)?.born;
            let r = self.obj_mut(reply.0)?;
            if r.kind != Some(Kind::Reply) || r.born != reply.1 || r.holds != Some((thread, born)) {
                return Err(Error::Internal);
            }
            r.holds = None;
            // A caller let go with no answer: the thread that took
            // it is given the hint to ask (kernel spec §6.2d).
            let taker = r.taker.take();
            // By the caller's doing, not by a server that has given its
            // Reply object away.
            let cut = taker.is_some() && r.caps != 0;
            if matches!(wait, Wait::Answering { .. }) {
                self.hint(taker)?;
            }
            // The time it lent comes back with it.
            self.unlend(reply.0, Some(thread), cut)?;
        }
        if let Wait::Notified { notification, .. } = wait {
            let born = self.obj(thread)?.born;
            let n = self.obj_mut(notification.0)?;
            if n.kind != Some(Kind::Notification)
                || n.born != notification.1
                || n.holds != Some((thread, born))
            {
                return Err(Error::Internal);
            }
            n.holds = None;
        }
        // A thread that waits for its fault to be heard made no call:
        // there is nothing to tell it, and it runs its instruction
        // again.
        let fault = matches!(
            wait,
            Wait::Calling { fault: true, .. } | Wait::Answering { fault: true, .. }
        );
        let t = self.obj_mut(thread)?;
        t.wait = None;
        t.until = None;
        t.answer = (!fault).then_some(answer);
        self.first_again(thread)?;
        self.woke(thread)?;
        Ok(())
    }

    /// The last capability to a Reply object is gone: the thread it held
    /// is let go, its call or receive failed.
    pub(crate) fn detach_reply(&mut self, reply: ObjId) -> Result<(), Error> {
        match self.obj(reply)?.holds {
            Some((thread, _)) => self.cancel_wait(thread, Error::PeerGone),
            None => Ok(()),
        }
    }

    /// The sender's side of a message through `endpoint`: its capability
    /// must still name the endpoint and carry the rights. Returns the
    /// badge.
    fn sender(cap: Cap, endpoint: ObjId, carries: bool) -> Result<u64, Error> {
        if cap.kind != Kind::Endpoint {
            return Err(Error::WrongKind);
        }
        if cap.obj != endpoint {
            return Err(Error::BadArgument);
        }
        if !cap.rights.contains(Rights::WRITE) || (carries && !cap.rights.contains(Rights::GRANT)) {
            return Err(Error::NoRights);
        }
        Ok(cap.badge)
    }

    /// The slots a thread named to receive into, found again now: each
    /// reached with what placing a capability needs, empty, free of a
    /// revoke, and named once.
    fn receiving_slots(&self, into: &NamedSlots) -> Result<Slots, Error> {
        let mut slots: Slots = [None; MAX_MESSAGE_CAPS];
        for (place, named) in slots.iter_mut().zip(into) {
            let Some(named) = named else { continue };
            let slot = self.resolve(self.rooted(named)?, named.addr, Reach::Place)?;
            self.validate(slot)?;
            *place = Some(slot);
        }
        for (i, a) in slots.iter().enumerate() {
            if a.is_some() && slots.iter().skip(i.saturating_add(1)).any(|b| b == a) {
                return Err(Error::BadArgument);
            }
        }
        for slot in slots.iter().flatten() {
            if self.slot(*slot)?.cap.is_some() {
                return Err(Error::OccupiedSlot);
            }
            if self.blocked(slot.cnode)? {
                return Err(Error::RevokeInProgress);
            }
        }
        Ok(slots)
    }

    /// The endpoint capability a caller sends through: at the address
    /// it named, or its own for a fault's report.
    fn sends_through(&self, caller: ObjId, via: Option<Named>) -> Result<Cap, Error> {
        let cap = match via {
            Some(via) => self.cap(self.resolve(self.rooted(&via)?, via.addr, Reach::Use)?)?,
            None => {
                let s = self.slot(Self::fault_slot(caller))?;
                s.cap.filter(|_| !s.zombie)
            }
        };
        cap.ok_or(Error::EmptySlot)
    }

    /// The caller's side of a meeting, found again now: its endpoint
    /// capability, and each capability it offers reached with what
    /// moving or copying it needs. Returns the badge and the slots.
    fn caller_fit(
        &self,
        caller: ObjId,
        via: Option<Named>,
        endpoint: ObjId,
        items: &NamedItems,
    ) -> Result<(u64, Items), Error> {
        let via = self.sends_through(caller, via)?;
        let carries = items.iter().any(Option::is_some);
        let badge = Self::sender(via, endpoint, carries)?;
        let mut given: Items = [None; MAX_MESSAGE_CAPS];
        for (place, item) in given.iter_mut().zip(items) {
            let Some((named, give)) = item else { continue };
            let slot = match give {
                Give::Move => self.resolve_removal(
                    self.rooted(named)?,
                    named.addr,
                    Reach::Take,
                    Reach::Take.needs().union(Reach::Own.needs()),
                )?,
                Give::Copy(_) => self.resolve(self.rooted(named)?, named.addr, Reach::Use)?,
            };
            *place = Some((slot, *give));
        }
        Ok((badge, given))
    }

    /// Whether a receiver can be handed a message now: its endpoint
    /// capability still names the endpoint with the read right, its
    /// Reply capability still names its Reply object with the write
    /// right, and the slots it named can be received into. Returns
    /// those slots.
    fn receiver_fit(
        &self,
        at: Named,
        by: Named,
        reply: ObjId,
        endpoint: ObjId,
        into: &NamedSlots,
    ) -> Result<Slots, Error> {
        let at = self.resolve(self.rooted(&at)?, at.addr, Reach::Use)?;
        let cap = self.cap(at)?.ok_or(Error::EmptySlot)?;
        if cap.kind != Kind::Endpoint {
            return Err(Error::WrongKind);
        }
        if cap.obj != endpoint {
            return Err(Error::BadArgument);
        }
        if !cap.rights.contains(Rights::READ) {
            return Err(Error::NoRights);
        }
        let by = self.resolve(self.rooted(&by)?, by.addr, Reach::Use)?;
        if self.written(by, Kind::Reply)?.obj != reply {
            return Err(Error::BadArgument);
        }
        self.receiving_slots(into)
    }

    /// The receiver that has waited longest at the endpoint and can
    /// still be served, with the slots it receives into. Those before
    /// it that cannot are taken out of the queue with their error, a
    /// unit of budget each; `Err(None)` when the budget ran out first.
    fn fit_receiver(
        &mut self,
        ep: (ObjId, u64),
        budget: &mut u32,
    ) -> Result<Option<(ObjId, Slots)>, Option<Error>> {
        // Each turn takes one receiver out, so the objects bound it.
        for _ in 0..=OBJS {
            let Some(receiver) = self.first_waiter(ep, true)? else {
                return Ok(None);
            };
            let Some(Wait::Receiving {
                at,
                by,
                reply,
                into,
                ..
            }) = self.obj(receiver)?.wait
            else {
                return Err(Some(Error::Internal));
            };
            match self.receiver_fit(at, by, reply.0, ep.0, &into) {
                Ok(slots) => return Ok(Some((receiver, slots))),
                Err(Error::Internal) => return Err(Some(Error::Internal)),
                Err(e) => {
                    *budget = budget.checked_sub(1).ok_or(None)?;
                    self.cancel_wait(receiver, e)?;
                }
            }
        }
        Err(Some(Error::Internal))
    }

    /// A name for the slot at `addr` from the CNode `root` as it is now.
    pub(crate) fn name(&self, root: ObjId, addr: SlotAddr) -> Named {
        let born = self.objs.get(usize::from(root.0)).map_or(0, |o| o.born);
        Named { root, born, addr }
    }

    /// The root CNode of a name, if it is still the CNode the name was
    /// made for.
    pub(crate) fn rooted(&self, named: &Named) -> Result<ObjId, Error> {
        let o = self
            .objs
            .get(usize::from(named.root.0))
            .ok_or(Error::InvalidSlot)?;
        if o.kind != Some(Kind::CNode) || o.born != named.born {
            return Err(Error::InvalidSlot);
        }
        Ok(named.root)
    }

    /// Whether a thread can be handed a message: one that is long
    /// only if it has a message buffer for the words (kernel spec
    /// §6.1.3). Judged where the two meet, like the slots.
    fn takes_words(&self, thread: ObjId, long: bool) -> Result<(), Error> {
        if long && self.thread_buffer(thread).is_none() {
            return Err(Error::NotAccepted);
        }
        Ok(())
    }

    pub(crate) fn may_block(&self, thread: ObjId) -> Result<u64, Error> {
        if !self.can_run(thread) || self.thread_space(thread).is_none() {
            return Err(Error::NotConfigured);
        }
        Ok(self.obj(thread)?.born)
    }

    /// As [`State::may_block`], for a receive: a thread that lacks
    /// nothing but time may wait to receive, for it is by waiting
    /// there that a passive server comes by time (kernel spec §6.2).
    /// It is the receiving half of the call in which its answer gave
    /// the caller's time back: it may be left with no SchedContext
    /// or on its reserve, whatever is left in that (review finding
    /// C-L-15).
    pub(crate) fn may_receive(&self, thread: ObjId) -> Result<u64, Error> {
        let t = self.obj(thread)?;
        let passive = t.kind == Some(Kind::Thread)
            && t.caps != 0
            && !t.dying
            && t.started
            && t.wait.is_none()
            && (t.sched.is_none() || self.on_reserve(thread)?);
        if !(passive || self.can_run(thread)) || self.thread_space(thread).is_none() {
            return Err(Error::NotConfigured);
        }
        Ok(t.born)
    }

    /// Nobody begins to wait at an endpoint whose memory is being taken
    /// back: every thread waiting there when it dies costs the revoker
    /// a step, and that number may only fall once the revoke has begun
    /// (review finding C50-4). A revoke of the endpoint capability's
    /// own copies does not destroy the endpoint and stops nobody.
    pub(crate) fn may_wait_at(&self, endpoint: ObjId) -> Result<(), Error> {
        match self.obj(endpoint)?.parent {
            Some(memory) if self.blocked(memory)? => Err(Error::RevokeInProgress),
            _ => Ok(()),
        }
    }

    /// `Call` on an endpoint, by the thread `caller`: send the message
    /// with the capabilities in `items` and wait for the answer, whose
    /// capabilities go into `into` if they are what `accept` allows. If
    /// a receiver waits, the message is delivered now (§6.1.1) and the
    /// receiver's Reply object holds the caller; otherwise the caller
    /// queues, its capabilities still in its slots. Either way the
    /// caller is waiting when this returns `Done`. Receivers that can
    /// no longer be served are sent away first, a unit of `budget`
    /// each; `Preempted` means the budget ran out at that and the call
    /// is to be made again.
    ///
    /// # Errors
    /// `NotConfigured` if the caller cannot run; the sender's errors of
    /// [`State::send`]; `OccupiedSlot` for a slot named for the answer
    /// that is not empty; with a receiver waiting, every error of the
    /// transfer that is the caller's doing, in which case the receiver
    /// still waits. A refused call has changed nothing but the queue of
    /// receivers.
    pub fn call(
        &mut self,
        caller: ObjId,
        via: SlotRef,
        items: &[(SlotRef, Give)],
        into: &[SlotRef],
        accept: Accept,
        budget: u32,
    ) -> Result<Progress, Error> {
        let mut named: NamedItems = [None; MAX_MESSAGE_CAPS];
        for (place, (slot, give)) in named.iter_mut().zip(pack_items(items)?.iter().flatten()) {
            *place = Some((self.name(slot.cnode, own(slot.index)), *give));
        }
        let into = pack_slots(into).map(|s| s.map(|s| self.name(s.cnode, own(s.index))));
        let via = self.name(via.cnode, own(via.index));
        self.call_named(
            caller,
            Some(via),
            named,
            (into, accept),
            (budget, FOREVER, false),
        )
    }

    /// [`State::call`] as a cell makes it: every slot is an address
    /// from the caller's root CNode, the one the capability in the
    /// thread's own slot names (kernel spec §4.2, `Thread.SetRoot`). The
    /// addresses are kept while the caller waits and followed again
    /// when a receiver meets it, and for the answer: what the caller
    /// could reach when it called but cannot reach any more is neither
    /// sent nor received into (review finding C45-2).
    ///
    /// # Errors
    /// As `call` and [`State::resolve`]; `NotConfigured` for a thread
    /// with no root CNode.
    pub fn call_at(
        &mut self,
        caller: ObjId,
        via: SlotAddr,
        items: &[(SlotAddr, Give)],
        into: &[SlotAddr],
        accept: Accept,
        budget: u32,
    ) -> Result<Progress, Error> {
        self.call_until(caller, via, items, (into, accept), budget, FOREVER)
    }

    /// [`State::call_at`] with a deadline, a count of the time
    /// counter (kernel spec §8.1), for the whole call: the wait for a
    /// receiver and the wait for the answer. When the time has
    /// reached it and the timer of the caller's core is looked at
    /// ([`State::expire`]) the call ends with `TimedOut`, wherever it
    /// stands: a queued caller leaves the queue with its capabilities
    /// still its own, and one a server has met is let go by the Reply
    /// object, whose later `reply` finds nobody. All ones is no
    /// deadline.
    ///
    /// # Errors
    /// As `call_at`; `BadArgument` for nought (a call always waits:
    /// `Send` is the trap that does not); `TimedOut`, with nothing
    /// changed, for a deadline that has passed.
    pub fn call_until(
        &mut self,
        caller: ObjId,
        via: SlotAddr,
        items: &[(SlotAddr, Give)],
        taking: (&[SlotAddr], Accept),
        budget: u32,
        deadline: u64,
    ) -> Result<Progress, Error> {
        self.call_with(caller, via, items, taking, budget, (deadline, false))
    }

    /// [`State::call_until`] with a message that may be long: one
    /// with more words than registers hold, the rest of which are in
    /// the caller's message buffer until a receiver meets it and are
    /// then copied into the receiver's (kernel spec §6.1.3). The model
    /// has no words, only who has a buffer when it is needed.
    ///
    /// # Errors
    /// As `call_until`. For a long message: `NotConfigured` if the
    /// caller has no buffer; `NotAccepted` if the receiver that waits
    /// has none, in which case the receiver still waits.
    pub fn call_with(
        &mut self,
        caller: ObjId,
        via: SlotAddr,
        items: &[(SlotAddr, Give)],
        taking: (&[SlotAddr], Accept),
        budget: u32,
        sent: (u64, bool),
    ) -> Result<Progress, Error> {
        let (into, accept) = taking;
        let (deadline, long) = sent;
        // The order of errors (kernel spec §6.1.2): the thread's own
        // state, then the capability it names, then the arguments.
        let root = self.thread_root(caller).ok_or(Error::NotConfigured)?;
        let found = self.resolve(root, via, Reach::Use)?;
        self.cap(found)?.ok_or(Error::EmptySlot)?;
        if deadline == 0 {
            return Err(Error::BadArgument);
        }
        if items.len() > MAX_MESSAGE_CAPS {
            return Err(Error::BadArgument);
        }
        let mut named: NamedItems = [None; MAX_MESSAGE_CAPS];
        for (place, (addr, give)) in named.iter_mut().zip(items) {
            *place = Some((self.name(root, *addr), *give));
        }
        let mut slots: NamedSlots = [None; MAX_MESSAGE_CAPS];
        for (place, addr) in slots.iter_mut().zip(into) {
            *place = Some(self.name(root, *addr));
        }
        let via = self.name(root, via);
        self.call_named(
            caller,
            Some(via),
            named,
            (slots, accept),
            (budget, deadline, long),
        )
    }

    /// A call, or (with `via` `None`) the report of a fault as one.
    fn call_named(
        &mut self,
        caller: ObjId,
        via: Option<Named>,
        items: NamedItems,
        taking: (NamedSlots, Accept),
        limits: (u32, u64, bool),
    ) -> Result<Progress, Error> {
        let (mut budget, until, long) = limits;
        let fault = via.is_none();
        let born = self.may_block(caller)?;
        // What does not fit in registers is sent from a buffer.
        if long && self.thread_buffer(caller).is_none() {
            return Err(Error::NotConfigured);
        }
        if until <= self.time {
            return Err(Error::TimedOut);
        }
        let (into, accept) = taking;
        let endpoint = self.sends_through(caller, via)?.obj;
        let (badge, given) = self.caller_fit(caller, via, endpoint, &items)?;
        self.receiving_slots(&into)?;
        self.may_wait_at(endpoint)?;
        let ep = (endpoint, self.obj(endpoint)?.born);
        let had = budget;
        let found = match self.fit_receiver(ep, &mut budget) {
            Ok(found) => found,
            Err(None) => return Ok(Progress::Preempted),
            Err(Some(e)) => return Err(e),
        };
        // An error leaves everything as it was. A call that has sent
        // receivers away has changed something, so it reports that work
        // and meets its error when it is made again.
        let sent = budget != had;
        let mut met = None;
        let whom = self.makes_for(caller)?;
        let wait = match found {
            Some((receiver, theirs)) => {
                let Some(Wait::Receiving {
                    reply,
                    accept: they,
                    ..
                }) = self.obj(receiver)?.wait
                else {
                    return Err(Error::Internal);
                };
                match self
                    .lend_fit(caller, receiver)
                    .and_then(|()| self.takes_words(receiver, long))
                    .and_then(|()| self.hand_over(given, theirs, they))
                {
                    Err(e) if sent && e != Error::Internal => return Ok(Progress::Preempted),
                    done => done?,
                }
                self.stop_listening(receiver)?;
                let r = self.obj_mut(receiver)?;
                r.wait = None;
                r.until = None;
                r.answer = Some(Ok(badge));
                self.takes_from(receiver, (badge, whom), Some(reply.1))?;
                self.obj_mut(reply.0)?.holds = Some((caller, born));
                self.met(reply.0)?;
                self.taken_by(reply.0, receiver)?;
                // A receiver with no time of its own runs on the
                // caller's (kernel spec §6.2).
                self.lend(caller, receiver, reply)?;
                self.woke(receiver)?;
                met = Some(receiver);
                Wait::Answering {
                    reply,
                    into,
                    accept,
                    fault,
                }
            }
            None => Wait::Calling {
                ep,
                since: self.stamp()?,
                via,
                items,
                into,
                accept,
                long,
                fault,
            },
        };
        // A thread that waits cannot be relied on to finish a revoke.
        self.give_up(caller)?;
        let c = self.obj_mut(caller)?;
        c.wait = Some(wait);
        c.answer = None;
        self.wait_has_deadline(caller, until)?;
        // Whose time it is, is read from the caller's wait.
        if let Some(receiver) = met {
            self.first_again(receiver)?;
        }
        Ok(Progress::Done)
    }

    /// The thread `thread`, which a core runs, has faulted (kernel
    /// spec §4.3a). With a fault endpoint that can be waited at, it
    /// waits there as a caller does, with a message the kernel wrote
    /// and nothing to send or take, until a handler answers; no end
    /// of that wait leaves it an answer. Without one it is suspended.
    /// Either way the fault is counted. `Preempted` means receivers
    /// that could not be served were sent away and the budget ran
    /// out: the thread is as it was, runs its instruction again and
    /// faults again.
    ///
    /// # Errors
    /// `NotConfigured` for a thread that cannot run, which no core
    /// runs. Nothing else: what a call would be refused for leaves
    /// the thread suspended.
    pub fn faulted(&mut self, thread: ObjId, budget: u32) -> Result<Progress, Error> {
        self.may_block(thread)?;
        let none: NamedItems = [None; MAX_MESSAGE_CAPS];
        let nowhere: NamedSlots = [None; MAX_MESSAGE_CAPS];
        // It takes nothing of the answer.
        let accept = Accept {
            moved: false,
            owner: false,
            kinds: crate::ipc::Kinds::NONE,
        };
        let limits = (budget, FOREVER, false);
        let heard = self.call_named(thread, None, none, (nowhere, accept), limits);
        match heard {
            Ok(Progress::Preempted) => return Ok(Progress::Preempted),
            Ok(Progress::Done) => {}
            Err(Error::Internal) => return Err(Error::Internal),
            // Nobody to hear of it: the thread stops, as if suspended.
            Err(_) => {
                self.give_up(thread)?;
                let t = self.obj_mut(thread)?;
                t.started = false;
                t.answer = None;
            }
        }
        let t = self.obj_mut(thread)?;
        t.faults = t.faults.saturating_add(1);
        Ok(Progress::Done)
    }

    /// `Recv` on an endpoint, by the thread `receiver`, with the Reply
    /// object named by the capability in `reply`: take the message of the
    /// caller that has waited longest, or wait for one. Callers that
    /// cannot be served any more are returned their error on the way.
    /// When this returns `Done`, either the receiver has a message
    /// ([`State::answer`] is the badge, and the Reply holds the caller)
    /// or it is waiting. Each caller sent away costs a unit of `budget`;
    /// `Preempted` means it ran out and the receive is to be made again.
    ///
    /// # Errors
    /// `NotConfigured` if the receiver cannot run; `InvalidSlot`,
    /// `EmptySlot`, `WrongKind`; `NoRights` without READ on `at` or WRITE
    /// on `reply`; `ReplyUsed` if the Reply object holds a thread;
    /// `BadArgument` for a slot named twice; `OccupiedSlot` for a slot to
    /// receive into that is not empty; `RevokeInProgress` for one that
    /// cannot be placed into.
    pub fn recv(
        &mut self,
        receiver: ObjId,
        at: SlotRef,
        reply: SlotRef,
        into: &[SlotRef],
        accept: Accept,
        budget: u32,
    ) -> Result<Progress, Error> {
        let into = pack_slots(into).map(|s| s.map(|s| self.name(s.cnode, own(s.index))));
        let caps = (
            self.name(at.cnode, own(at.index)),
            self.name(reply.cnode, own(reply.index)),
        );
        self.recv_named(receiver, caps, (into, accept), (budget, Some(FOREVER)))
    }

    /// [`State::recv`] as a cell makes it: every slot is an address
    /// from the receiver's root CNode, kept while it waits and followed
    /// again at each meeting.
    ///
    /// # Errors
    /// As `recv` and [`State::resolve`]; `NotConfigured` for a thread
    /// with no root CNode.
    pub fn recv_at(
        &mut self,
        receiver: ObjId,
        at: SlotAddr,
        reply: SlotAddr,
        into: &[SlotAddr],
        accept: Accept,
        budget: u32,
    ) -> Result<Progress, Error> {
        self.recv_until(receiver, (at, reply), (into, accept), budget, FOREVER)
    }

    /// [`State::recv_at`] with a deadline, a count of the time
    /// counter (kernel spec §8.1). A caller that waits is met
    /// whatever the deadline. With none there, nought does not wait
    /// (`NotReady`), all ones waits for good, and any other count
    /// ends the wait with `TimedOut` once the time has reached it and
    /// the timer of the receiver's core is looked at
    /// ([`State::expire`]): the Reply object is free again.
    ///
    /// # Errors
    /// As `recv_at`; `NotReady` for nought with no caller to meet;
    /// `TimedOut` for a deadline that has passed. Both after the
    /// callers that could not be served were sent away, as a receive
    /// that waits does.
    pub fn recv_until(
        &mut self,
        receiver: ObjId,
        caps: (SlotAddr, SlotAddr),
        taking: (&[SlotAddr], Accept),
        budget: u32,
        deadline: u64,
    ) -> Result<Progress, Error> {
        let ((at, reply), (into, accept)) = (caps, taking);
        let until = (deadline != 0).then_some(deadline);
        let root = self.thread_root(receiver).ok_or(Error::NotConfigured)?;
        let mut slots: NamedSlots = [None; MAX_MESSAGE_CAPS];
        for (place, addr) in slots.iter_mut().zip(into) {
            *place = Some(self.name(root, *addr));
        }
        let caps = (self.name(root, at), self.name(root, reply));
        self.recv_named(receiver, caps, (slots, accept), (budget, until))
    }

    /// The bits at the notification the thread is bound to. For
    /// checkers.
    #[must_use]
    pub fn bound_bits(&self, thread: ObjId) -> u64 {
        self.bound_of(thread).map_or(0, |n| self.bits_of(n))
    }

    /// Answer a receive with the bits of the notification it listens
    /// to, if there are any: whether it did.
    fn hears_bits(
        &mut self,
        receiver: ObjId,
        listens: Option<(ObjId, u64)>,
    ) -> Result<bool, Error> {
        let Some(n) = listens else {
            return Ok(false);
        };
        let word = self.obj(n.0)?.signalled;
        if word == 0 {
            return Ok(false);
        }
        self.obj_mut(n.0)?.signalled = 0;
        let r = self.obj_mut(receiver)?;
        r.answer = Some(Ok(word));
        r.heard = true;
        // Whatever it went on with is behind it.
        r.cut_for = None;
        self.takes_from(receiver, (0, 0), None)?;
        Ok(true)
    }

    /// The notification a receiver listens to, which it has a
    /// capability of its own to: with no bits there its memory must not
    /// be being taken back, and its one place not be another thread's
    /// that can still be served.
    fn listens_to(&self, receiver: ObjId) -> Result<Option<(ObjId, u64)>, Error> {
        let Some(id) = self.bound_of(receiver) else {
            return Ok(None);
        };
        let n = *self.obj(id)?;
        if n.signalled == 0 {
            self.may_wait_at(id)?;
            if let Some((held, _)) = n.holds {
                if self.waiter_fit(held, id).is_ok() {
                    return Err(Error::AlreadyBound);
                }
            }
        }
        Ok(Some((id, n.born)))
    }

    fn recv_named(
        &mut self,
        receiver: ObjId,
        caps: (Named, Named),
        taking: (NamedSlots, Accept),
        limits: (u32, Option<u64>),
    ) -> Result<Progress, Error> {
        let (mut budget, until) = limits;
        let born = self.may_receive(receiver)?;
        let ((at, by), (into, accept)) = (caps, taking);
        let own = self.resolve(self.rooted(&at)?, at.addr, Reach::Use)?;
        let rcap = self.cap(own)?.ok_or(Error::EmptySlot)?;
        if rcap.kind != Kind::Endpoint {
            return Err(Error::WrongKind);
        }
        if !rcap.rights.contains(Rights::READ) {
            return Err(Error::NoRights);
        }
        let pcap = self.written(
            self.resolve(self.rooted(&by)?, by.addr, Reach::Use)?,
            Kind::Reply,
        )?;
        let robj = *self.obj(pcap.obj)?;
        if robj.holds.is_some() {
            return Err(Error::ReplyUsed);
        }
        let slots = self.receiving_slots(&into)?;
        self.may_wait_at(rcap.obj)?;
        let ep = (rcap.obj, self.obj(rcap.obj)?.born);
        let reply = (pcap.obj, robj.born);
        // The notification the receiver also listens to (kernel spec
        // §6.3a) is the one it has a capability of its own to. Bits that are there
        // are the answer before any caller, and nothing else changes;
        // but not twice running: after such an answer a caller that
        // waits is met first, so whoever may signal cannot keep the
        // callers out (review finding C-N-3). The flag stands through a
        // receive that is preempted, which so looks at the callers
        // again.
        let listens = self.listens_to(receiver)?;
        if !self.obj(receiver)?.heard && self.hears_bits(receiver, listens)? {
            return Ok(Progress::Done);
        }
        // Each turn takes one caller out of the queue, so the number of
        // objects bounds the loop.
        let had = budget;
        for _ in 0..OBJS {
            let Some(caller) = self.first_waiter(ep, false)? else {
                break;
            };
            let c = *self.obj(caller)?;
            let Some(Wait::Calling {
                via,
                items,
                into: theirs,
                accept: they,
                long,
                fault,
                ..
            }) = c.wait
            else {
                return Err(Error::Internal);
            };
            // A caller that lost its buffer has nothing to send from;
            // a receiver without one cannot take what is long. Either
            // way the caller has the error and the receiver looks on.
            let met = self
                .caller_fit(caller, via, ep.0, &items)
                .and_then(|(badge, given)| {
                    if long && self.thread_buffer(caller).is_none() {
                        return Err(Error::NotConfigured);
                    }
                    self.lend_fit(caller, receiver)?;
                    self.takes_words(receiver, long)?;
                    self.hand_over(given, slots, accept).map(|()| badge)
                });
            match met {
                Ok(badge) => {
                    self.obj_mut(caller)?.wait = Some(Wait::Answering {
                        reply,
                        into: theirs,
                        accept: they,
                        fault,
                    });
                    self.obj_mut(reply.0)?.holds = Some((caller, c.born));
                    self.met(reply.0)?;
                    self.taken_by(reply.0, receiver)?;
                    let whom = self.makes_for(caller)?;
                    self.lend(caller, receiver, reply)?;
                    // Both on reserves: the work goes on for the
                    // time the caller's was cut from.
                    let goes_on = self.on_reserve(caller)? && self.on_reserve(receiver)?;
                    let r = self.obj_mut(receiver)?;
                    r.cut_for = c.cut_for.filter(|_| goes_on);
                    r.answer = Some(Ok(badge));
                    r.heard = false;
                    self.takes_from(receiver, (badge, whom), Some(reply.1))?;
                    return Ok(Progress::Done);
                }
                Err(Error::Internal) => return Err(Error::Internal),
                Err(e) => {
                    let Some(left) = budget.checked_sub(1) else {
                        return Ok(Progress::Preempted);
                    };
                    budget = left;
                    // A fault that cannot be heard here is decided
                    // afresh when the thread has run again.
                    let t = self.obj_mut(caller)?;
                    t.wait = None;
                    t.until = None;
                    t.answer = (!fault).then_some(Err(e));
                    self.first_again(caller)?;
                    self.woke(caller)?;
                }
            }
        }
        // Nobody to meet: the bits that waited their turn answer.
        if self.hears_bits(receiver, listens)? {
            return Ok(Progress::Done);
        }
        // An error only when nothing has changed (kernel spec §6.1.2):
        // a receive that sent callers away and would now be refused
        // is preempted instead, and made again meets the refusal.
        let refused = match until {
            // A receive that only asks does not wait, nor one whose
            // time has come.
            None => Some(Error::NotReady),
            Some(until) if until <= self.time => Some(Error::TimedOut),
            Some(_) => None,
        };
        let until = match (refused, until) {
            (None, Some(until)) => until,
            (Some(e), _) if budget == had => return Err(e),
            _ => return Ok(Progress::Preempted),
        };
        // The waiter's place at the notification: whoever has it and
        // can no longer be served is sent away now, as a thread that
        // comes to wait there would send it (review finding C-N-1).
        if let Some(n) = listens {
            if let Some((held, _)) = self.obj(n.0)?.holds {
                if let Err(why) = self.waiter_fit(held, n.0) {
                    self.cancel_wait(held, why)?;
                }
            }
        }
        self.give_up(receiver)?;
        // A thread that waits to receive has no need of its reserve.
        self.reserve_rests(receiver)?;
        let since = self.stamp()?;
        if let Some(n) = listens {
            self.obj_mut(n.0)?.holds = Some((receiver, born));
        }
        let t = self.obj_mut(receiver)?;
        t.wait = Some(Wait::Receiving {
            ep,
            since,
            at,
            by,
            reply,
            into,
            accept,
            also: listens,
        });
        t.answer = None;
        t.heard = false;
        t.cut_for = None;
        self.takes_from(receiver, (0, 0), None)?;
        self.obj_mut(reply.0)?.holds = Some((receiver, born));
        self.wait_has_deadline(receiver, until)?;
        Ok(Progress::Done)
    }

    /// Answer the call a Reply object holds, with the capabilities in
    /// `items`, and let the caller go. The caller's slots for them are
    /// found again now, by the addresses it gave.
    ///
    /// What the caller cannot take is the caller's loss, never the
    /// server's wait (review finding C-K4-1): if the slots it named
    /// cannot be received into now, or it does not accept what is
    /// offered, no capability moves, the caller is let go with that
    /// error as its answer, and the server is told
    /// [`Answered::WithoutCapabilities`]. Its Reply object is free
    /// either way. Were the answer refused instead, a client that
    /// filled its own slots would keep the server's Reply object for
    /// as long as the server went on trying.
    ///
    /// # Errors
    /// The server's own, with nothing changed and the caller still
    /// held: `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights` (needs
    /// WRITE on the Reply capability); `ReplyUsed` if the Reply holds no
    /// caller; `BadArgument` for an item named twice; and what copying
    /// or giving away its items is refused for.
    pub fn reply(&mut self, reply: SlotRef, items: &[(SlotRef, Give)]) -> Result<Answered, Error> {
        self.reply_from(None, reply, items)
    }

    /// [`State::reply`] by the thread `server`, with an answer that
    /// may be long (`Some`): the words registers do not hold are in
    /// the server's message buffer and go into the caller's.
    ///
    /// # Errors
    /// As `reply`; for a long answer, `NotConfigured` if the server
    /// has no buffer. A caller without one is let go with
    /// `NotAccepted` and no capability moves: the caller's loss, as
    /// for slots it cannot receive into.
    pub fn reply_from(
        &mut self,
        long: Option<ObjId>,
        reply: SlotRef,
        items: &[(SlotRef, Give)],
    ) -> Result<Answered, Error> {
        let pcap = self.written(reply, Kind::Reply)?;
        let items = pack_items(items)?;
        let Some((caller, _)) = self.obj(pcap.obj)?.holds else {
            return Err(Error::ReplyUsed);
        };
        let Some(Wait::Answering {
            into,
            accept,
            fault,
            ..
        }) = self.obj(caller)?.wait
        else {
            return Err(Error::ReplyUsed);
        };
        if long.is_some_and(|server| self.thread_buffer(server).is_none()) {
            return Err(Error::NotConfigured);
        }
        // The answer to a fault only lets the thread go on: it takes
        // no word and no capability of it (kernel spec §4.3a).
        let mut answer = if fault {
            Ok(0)
        } else {
            self.takes_words(caller, long.is_some()).map(|()| 0)
        };
        let fits = answer.is_ok();
        if items.iter().any(Option::is_some) {
            // The server's items first: each is there, none twice.
            let mut offered = [None; MAX_MESSAGE_CAPS];
            for (place, item) in offered.iter_mut().zip(items.iter()) {
                let Some((src, give)) = *item else { continue };
                if items.iter().flatten().filter(|(s, _)| *s == src).count() > 1 {
                    return Err(Error::BadArgument);
                }
                *place = Some((self.cap(src)?.ok_or(Error::EmptySlot)?, give));
            }
            // Then the caller's side, as it is now.
            let taken = self.receiving_slots(&into).and_then(|slots| {
                for (item, dst) in offered.iter().zip(slots.iter()) {
                    let Some((cap, give)) = *item else { continue };
                    if !accept.takes(cap.rights, cap.kind, give) {
                        return Err(Error::NotAccepted);
                    }
                    if dst.is_none() {
                        return Err(Error::OccupiedSlot);
                    }
                }
                Ok(slots)
            });
            match taken {
                // A caller that cannot take the words takes nothing.
                _ if !fits => {}
                Ok(slots) => self.hand_over(items, slots, accept)?,
                Err(Error::Internal) => return Err(Error::Internal),
                Err(e) => answer = Err(e),
            }
        }
        self.was_answered(pcap.obj)?;
        let p = self.obj_mut(pcap.obj)?;
        p.holds = None;
        p.taker = None;
        p.answered = p.answered.checked_add(1).ok_or(Error::Internal)?;
        let c = self.obj_mut(caller)?;
        c.wait = None;
        c.until = None;
        c.answer = (!fault).then_some(answer);
        // The time the caller lent comes back with the answer.
        self.unlend(pcap.obj, Some(caller), false)?;
        self.first_again(caller)?;
        self.woke(caller)?;
        Ok(match answer {
            Ok(_) => Answered::Whole,
            Err(_) => Answered::WithoutCapabilities,
        })
    }

    /// The `Send` trap: deliver a message to a receiver that is already
    /// waiting, or not at all. The receiver's Reply object is not used.
    ///
    /// # Errors
    /// As the sender's side of [`State::send`]; `NotReady` if no
    /// receiver that can be served waits; every error of the transfer
    /// that is the sender's doing. Budget and `Preempted` as for
    /// [`State::call`].
    pub fn send_now(
        &mut self,
        via: SlotRef,
        items: &[(SlotRef, Give)],
        budget: u32,
    ) -> Result<Progress, Error> {
        self.send_from((None, false), via, items, budget)
    }

    /// [`State::send_now`] by the thread `from.0`, with a message
    /// that may be long (`from.1`): the words registers do not hold
    /// are in the sender's message buffer and go into the receiver's.
    ///
    /// # Errors
    /// As `send_now`; for a long message, `NotConfigured` if the
    /// sender has no buffer, and `NotAccepted` if the receiver that
    /// waits has none, which then still waits.
    pub fn send_from(
        &mut self,
        from: (Option<ObjId>, bool),
        via: SlotRef,
        items: &[(SlotRef, Give)],
        mut budget: u32,
    ) -> Result<Progress, Error> {
        let items = pack_items(items)?;
        let endpoint = self.cap(via)?.ok_or(Error::EmptySlot)?.obj;
        let carries = items.iter().any(Option::is_some);
        let badge = Self::sender(self.cap(via)?.ok_or(Error::EmptySlot)?, endpoint, carries)?;
        let (sender, long) = from;
        if long && sender.and_then(|t| self.thread_buffer(t)).is_none() {
            return Err(Error::NotConfigured);
        }
        let ep = (endpoint, self.obj(endpoint)?.born);
        let had = budget;
        let found = match self.fit_receiver(ep, &mut budget) {
            Ok(found) => found,
            Err(None) => return Ok(Progress::Preempted),
            Err(Some(e)) => return Err(e),
        };
        // As for a call: an error only when nothing has changed.
        let sent = budget != had;
        let Some((receiver, into)) = found else {
            return if sent {
                Ok(Progress::Preempted)
            } else {
                Err(Error::NotReady)
            };
        };
        let Some(Wait::Receiving { reply, accept, .. }) = self.obj(receiver)?.wait else {
            return Err(Error::Internal);
        };
        match self
            .takes_words(receiver, long)
            .and_then(|()| self.hand_over(items, into, accept))
        {
            Err(e) if sent && e != Error::Internal => return Ok(Progress::Preempted),
            done => done?,
        }
        self.obj_mut(reply.0)?.holds = None;
        self.stop_listening(receiver)?;
        let whom = sender.map_or(Ok(0), |t| self.makes_for(t))?;
        let r = self.obj_mut(receiver)?;
        r.wait = None;
        r.until = None;
        r.answer = Some(Ok(badge));
        self.takes_from(receiver, (badge, whom), None)?;
        self.first_again(receiver)?;
        self.woke(receiver)?;
        Ok(Progress::Done)
    }
}
