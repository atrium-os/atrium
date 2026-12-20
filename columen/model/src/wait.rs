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
//!   caller's side fails the call.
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

use crate::ipc::{Accept, Give, Items, Slots, MAX_MESSAGE_CAPS};
use crate::state::{Error, Kind, ObjId, Progress, Rights, SlotRef, State};

/// What a thread is blocked in.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Wait {
    /// In a call, queued at the endpoint: no receiver has met it yet.
    Calling {
        /// The endpoint, and when it was made.
        ep: (ObjId, u64),
        /// Its place in the queue: earlier is served first.
        since: u64,
        /// The caller's endpoint capability.
        via: SlotRef,
        /// The capabilities offered, still in the caller's slots.
        items: Items,
        /// Where the caller takes capabilities that come with the answer.
        into: Slots,
        /// What it accepts of them.
        accept: Accept,
    },
    /// In a receive, with no caller yet.
    Receiving {
        /// The endpoint, and when it was made.
        ep: (ObjId, u64),
        /// Its place among the receivers.
        since: u64,
        /// The receiver's endpoint capability.
        at: SlotRef,
        /// The Reply object that will hold the caller.
        reply: (ObjId, u64),
        /// Where the receiver takes capabilities.
        into: Slots,
        /// What it accepts.
        accept: Accept,
    },
    /// In a call, delivered: held by the receiver's Reply object.
    Answering {
        /// The Reply object.
        reply: (ObjId, u64),
        /// As in `Calling`.
        into: Slots,
        /// As in `Calling`.
        accept: Accept,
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

    /// The thread that has waited longest at the endpoint: a receiver,
    /// or a caller.
    fn first_waiter(&self, endpoint: (ObjId, u64), receiver: bool) -> Result<Option<ObjId>, Error> {
        let mut best: Option<(u64, usize)> = None;
        for (i, t) in self.objs.iter().enumerate() {
            let since = match t.wait {
                Some(Wait::Calling { ep, since, .. }) if !receiver && ep == endpoint => since,
                Some(Wait::Receiving { ep, since, .. }) if receiver && ep == endpoint => since,
                _ => continue,
            };
            if best.is_none_or(|(s, _)| since < s) {
                best = Some((since, i));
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
        let Some(wait) = self.obj(thread)?.wait else {
            return Ok(());
        };
        if let Wait::Receiving { reply, .. } | Wait::Answering { reply, .. } = wait {
            let born = self.obj(thread)?.born;
            let r = self.obj_mut(reply.0)?;
            if r.kind != Some(Kind::Reply) || r.born != reply.1 || r.holds != Some((thread, born)) {
                return Err(Error::Internal);
            }
            r.holds = None;
        }
        let t = self.obj_mut(thread)?;
        t.wait = None;
        t.answer = Some(Err(why));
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
    fn sender(&self, via: SlotRef, endpoint: ObjId, carries: bool) -> Result<u64, Error> {
        let cap = self.cap(via)?.ok_or(Error::EmptySlot)?;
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

    /// Whether a receiver can be handed a message now: its capability
    /// still names the endpoint with the read right, and each slot it
    /// named is empty and can be placed into.
    fn receiver_fit(&self, at: SlotRef, endpoint: ObjId, into: &Slots) -> Result<(), Error> {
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
        for slot in into.iter().flatten() {
            self.validate(*slot)?;
            if self.slot(*slot)?.cap.is_some() {
                return Err(Error::OccupiedSlot);
            }
            if self.blocked(slot.cnode)? {
                return Err(Error::RevokeInProgress);
            }
        }
        Ok(())
    }

    /// The receiver that has waited longest at the endpoint and can
    /// still be served. Those before it that cannot are taken out of
    /// the queue with their error, a unit of budget each; `Err(None)`
    /// when the budget ran out first.
    fn fit_receiver(
        &mut self,
        ep: (ObjId, u64),
        budget: &mut u32,
    ) -> Result<Option<ObjId>, Option<Error>> {
        // Each turn takes one receiver out, so the objects bound it.
        for _ in 0..=OBJS {
            let Some(receiver) = self.first_waiter(ep, true)? else {
                return Ok(None);
            };
            let Some(Wait::Receiving { at, into, .. }) = self.obj(receiver)?.wait else {
                return Err(Some(Error::Internal));
            };
            match self.receiver_fit(at, ep.0, &into) {
                Ok(()) => return Ok(Some(receiver)),
                Err(Error::Internal) => return Err(Some(Error::Internal)),
                Err(e) => {
                    *budget = budget.checked_sub(1).ok_or(None)?;
                    self.cancel_wait(receiver, e)?;
                }
            }
        }
        Err(Some(Error::Internal))
    }

    fn may_block(&self, thread: ObjId) -> Result<u64, Error> {
        if !self.can_run(thread) || self.thread_space(thread).is_none() {
            return Err(Error::NotConfigured);
        }
        Ok(self.obj(thread)?.born)
    }

    /// The slots a thread names to receive into: each once.
    fn named_once(&self, into: &Slots) -> Result<(), Error> {
        for (i, a) in into.iter().enumerate() {
            let Some(a) = a else { continue };
            self.validate(*a)?;
            if into
                .iter()
                .skip(i.saturating_add(1))
                .any(|b| *b == Some(*a))
            {
                return Err(Error::BadArgument);
            }
        }
        Ok(())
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
        mut budget: u32,
    ) -> Result<Progress, Error> {
        let born = self.may_block(caller)?;
        let items = pack_items(items)?;
        let into = pack_slots(into);
        self.named_once(&into)?;
        for slot in into.iter().flatten() {
            if self.slot(*slot)?.cap.is_some() {
                return Err(Error::OccupiedSlot);
            }
        }
        let endpoint = self.cap(via)?.ok_or(Error::EmptySlot)?.obj;
        let carries = items.iter().any(Option::is_some);
        let badge = self.sender(via, endpoint, carries)?;
        let ep = (endpoint, self.obj(endpoint)?.born);
        let found = match self.fit_receiver(ep, &mut budget) {
            Ok(found) => found,
            Err(None) => return Ok(Progress::Preempted),
            Err(Some(e)) => return Err(e),
        };
        let wait = match found {
            Some(receiver) => {
                let Some(Wait::Receiving {
                    reply,
                    into: theirs,
                    accept: they,
                    ..
                }) = self.obj(receiver)?.wait
                else {
                    return Err(Error::Internal);
                };
                self.hand_over(items, theirs, they)?;
                let r = self.obj_mut(receiver)?;
                r.wait = None;
                r.answer = Some(Ok(badge));
                self.obj_mut(reply.0)?.holds = Some((caller, born));
                Wait::Answering {
                    reply,
                    into,
                    accept,
                }
            }
            None => Wait::Calling {
                ep,
                since: self.stamp()?,
                via,
                items,
                into,
                accept,
            },
        };
        // A thread that waits cannot be relied on to finish a revoke.
        self.give_up(caller)?;
        let c = self.obj_mut(caller)?;
        c.wait = Some(wait);
        c.answer = None;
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
        mut budget: u32,
    ) -> Result<Progress, Error> {
        let born = self.may_block(receiver)?;
        let rcap = self.cap(at)?.ok_or(Error::EmptySlot)?;
        if rcap.kind != Kind::Endpoint {
            return Err(Error::WrongKind);
        }
        if !rcap.rights.contains(Rights::READ) {
            return Err(Error::NoRights);
        }
        let pcap = self.written(reply, Kind::Reply)?;
        let robj = *self.obj(pcap.obj)?;
        if robj.holds.is_some() {
            return Err(Error::ReplyUsed);
        }
        let into = pack_slots(into);
        self.named_once(&into)?;
        self.receiver_fit(at, rcap.obj, &into)?;
        let ep = (rcap.obj, self.obj(rcap.obj)?.born);
        let reply = (pcap.obj, robj.born);
        // Each turn takes one caller out of the queue, so the number of
        // objects bounds the loop.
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
                ..
            }) = c.wait
            else {
                return Err(Error::Internal);
            };
            let carries = items.iter().any(Option::is_some);
            let met = self
                .sender(via, ep.0, carries)
                .and_then(|badge| self.hand_over(items, into, accept).map(|()| badge));
            match met {
                Ok(badge) => {
                    self.obj_mut(caller)?.wait = Some(Wait::Answering {
                        reply,
                        into: theirs,
                        accept: they,
                    });
                    self.obj_mut(reply.0)?.holds = Some((caller, c.born));
                    self.obj_mut(receiver)?.answer = Some(Ok(badge));
                    return Ok(Progress::Done);
                }
                Err(Error::Internal) => return Err(Error::Internal),
                Err(e) => {
                    let Some(left) = budget.checked_sub(1) else {
                        return Ok(Progress::Preempted);
                    };
                    budget = left;
                    let t = self.obj_mut(caller)?;
                    t.wait = None;
                    t.answer = Some(Err(e));
                }
            }
        }
        self.give_up(receiver)?;
        let since = self.stamp()?;
        let t = self.obj_mut(receiver)?;
        t.wait = Some(Wait::Receiving {
            ep,
            since,
            at,
            reply,
            into,
            accept,
        });
        t.answer = None;
        self.obj_mut(reply.0)?.holds = Some((receiver, born));
        Ok(Progress::Done)
    }

    /// Answer the call a Reply object holds, with the capabilities in
    /// `items`, and let the caller go.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights` (needs WRITE
    /// on the Reply capability); `ReplyUsed` if the Reply holds no
    /// caller; every error of the transfer, among them `NotAccepted` and
    /// `OccupiedSlot` from the caller's side, in which case nothing has
    /// changed and the call can be answered again, without capabilities.
    pub fn reply(&mut self, reply: SlotRef, items: &[(SlotRef, Give)]) -> Result<(), Error> {
        let pcap = self.written(reply, Kind::Reply)?;
        let items = pack_items(items)?;
        let Some((caller, _)) = self.obj(pcap.obj)?.holds else {
            return Err(Error::ReplyUsed);
        };
        let Some(Wait::Answering { into, accept, .. }) = self.obj(caller)?.wait else {
            return Err(Error::ReplyUsed);
        };
        self.hand_over(items, into, accept)?;
        self.obj_mut(pcap.obj)?.holds = None;
        let c = self.obj_mut(caller)?;
        c.wait = None;
        c.answer = Some(Ok(0));
        Ok(())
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
        mut budget: u32,
    ) -> Result<Progress, Error> {
        let items = pack_items(items)?;
        let endpoint = self.cap(via)?.ok_or(Error::EmptySlot)?.obj;
        let carries = items.iter().any(Option::is_some);
        let badge = self.sender(via, endpoint, carries)?;
        let ep = (endpoint, self.obj(endpoint)?.born);
        let receiver = match self.fit_receiver(ep, &mut budget) {
            Ok(found) => found.ok_or(Error::NotReady)?,
            Err(None) => return Ok(Progress::Preempted),
            Err(Some(e)) => return Err(e),
        };
        let Some(Wait::Receiving {
            reply,
            into,
            accept,
            ..
        }) = self.obj(receiver)?.wait
        else {
            return Err(Error::Internal);
        };
        self.hand_over(items, into, accept)?;
        self.obj_mut(reply.0)?.holds = None;
        let r = self.obj_mut(receiver)?;
        r.wait = None;
        r.answer = Some(Ok(badge));
        Ok(Progress::Done)
    }
}
