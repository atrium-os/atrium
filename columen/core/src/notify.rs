//! Notifications: `Signal` and `Wait` (kernel spec §6.3; the model's
//! `notify.rs`, where the rules are written out).
//!
//! What is the kernel's own: the word of bits and the one thread that
//! waits are two words of the object, the thread names the
//! notification back, and both ends are read whenever either is
//! followed. A signal is a fixed number of loads and stores: there is
//! no list to walk.

use crate::addr::Reach;
use crate::clock::FOREVER;
use crate::handle::Header;
use crate::kernel::{has, Kernel, SlotName, Stop};
use crate::mem::{Fault, Mem};
use crate::object::Waiting;
use columen_abi::{Error, ObjectType, Rights, SlotAddr};

/// How a `Wait` went.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Waited {
    /// Bits were there: the thread has them as its answer and goes on.
    Had(u64),
    /// None were: the thread waits.
    Waits,
}

/// How a `Signal` went. The caller is told none of it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Signalled {
    /// Nobody waited: the bits are in the word.
    Kept,
    /// The waiter was woken with the word.
    Woke(Header),
    /// The waiter could no longer be served: it was sent away with its
    /// error, and the bits are in the word.
    SentAway(Header),
}

impl<M: Mem> Kernel<M> {
    /// Whether the thread waiting at `notification` can still be
    /// served: the capability it named is still there, names the
    /// notification and carries the read right.
    pub(crate) fn waiter_fit(&self, waiter: Header, notification: Header) -> Result<(), Stop> {
        // A thread that waits there named the capability for that
        // wait; one that listens while it receives is bound by an
        // address, which is what it listens by.
        let via = match waiter.wait(&self.mem, self.keys)? {
            Some(Waiting::Notified(_)) => self.wait_names(waiter)?.via,
            _ => self.bound_of(waiter)?.ok_or(Fault::Corrupt(waiter.at()))?,
        };
        let root = self.rooted(waiter)?;
        let (_, cap) = self.named_cap(self.resolve(root, via, Reach::Use)?)?;
        if cap.kind != ObjectType::Notification {
            return Err(Error::WrongKind.into());
        }
        if cap.object != notification {
            return Err(Error::BadArgument.into());
        }
        if !has(cap.rights, Rights::READ) {
            return Err(Error::NoRights.into());
        }
        Ok(())
    }

    /// `Signal` through the capability in `via`: its badge's bits, or
    /// bit 0 if it has none, are added to the notification's word, and
    /// the thread waiting there is woken with the word. One step.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`; `NoRights` without the
    /// write right. A refused signal has changed nothing.
    pub fn signal(&mut self, via: SlotName) -> Result<Signalled, Stop> {
        let cap = self.written(via, ObjectType::Notification)?;
        let badge = self.validate(via)?.badge(&self.mem)?;
        self.signal_object(cap.object, if badge == 0 { 1 } else { badge })
    }

    /// The same by the kernel itself, for an interrupt: no capability
    /// is looked at.
    ///
    /// # Errors
    /// `Corrupt` if the object is no notification, there are no bits,
    /// or the two ends of a wait disagree.
    pub(crate) fn signal_object(
        &mut self,
        notification: Header,
        bits: u64,
    ) -> Result<Signalled, Stop> {
        if bits == 0 {
            return Err(Fault::Corrupt(notification.at()).into());
        }
        let held = notification.signalled(&self.mem)?;
        let Some(waiter) = notification.waiter(&self.mem, self.keys)? else {
            notification.set_signalled(&mut self.mem, held | bits)?;
            return Ok(Signalled::Kept);
        };
        match self.waiter_fit(waiter, notification) {
            Ok(()) => {}
            Err(Stop::Refused(why)) => {
                self.cancel_wait(waiter, why)?;
                notification.set_signalled(&mut self.mem, held | bits)?;
                return Ok(Signalled::SentAway(waiter));
            }
            Err(fault) => return Err(fault),
        }
        // A thread waits only at an empty word.
        if held != 0 {
            return Err(Fault::Corrupt(notification.at()).into());
        }
        // A thread that listened while it waited to receive leaves
        // the endpoint and its Reply object with it, and is told by
        // the kernel's mark that this is no message.
        let wait = waiter
            .wait(&self.mem, self.keys)?
            .ok_or(Fault::Corrupt(waiter.at()))?;
        self.leave(waiter, wait)?;
        waiter.set_answer(&mut self.mem, Some(Ok(bits)))?;
        if matches!(wait, Waiting::Receiving(..)) {
            waiter.set_message(&mut self.mem, Some(crate::wait::Message::NOTIFIED))?;
        }
        self.requeue(waiter)?;
        Ok(Signalled::Woke(waiter))
    }

    /// `Wait` by the thread `waiter` on the notification named by the
    /// capability at `at`, an address from its root CNode that is kept
    /// while it waits and followed again when a signal comes: take
    /// the word if it has bits, else wait for the next signal, or
    /// with `block` unset say `NotReady`.
    ///
    /// # Errors
    /// `NotConfigured` if the thread cannot run or has no root CNode;
    /// the errors of [`Kernel::resolve`]; `EmptySlot`, `WrongKind`;
    /// `NoRights` without the read right; with no bits there,
    /// `NotReady` for a look that does not wait, `RevokeInProgress`
    /// if the notification's memory is being taken back, and
    /// `AlreadyBound` if another thread waits there and can still be
    /// served. A refused wait has changed nothing.
    pub fn wait_on(&mut self, waiter: Header, at: SlotAddr, block: bool) -> Result<Waited, Stop> {
        self.wait_for(waiter, at, block.then_some(FOREVER))
    }

    /// The same with a deadline (kernel spec §8.1), a count of the
    /// time counter: with no bits there, 0 says `NotReady` as a look
    /// does, a count the time has reached says `TimedOut`,
    /// [`FOREVER`] waits with no deadline, and any other count waits
    /// until a signal comes or the time reaches it, when the wait
    /// ends with `TimedOut`. Bits that are there are taken whatever
    /// the deadline.
    ///
    /// # Errors
    /// As [`Kernel::wait_on`]; `TimedOut`; `BadArgument` for a
    /// deadline in a kernel that has no cores, which has no timer.
    pub fn wait_until(
        &mut self,
        waiter: Header,
        at: SlotAddr,
        deadline: u64,
    ) -> Result<Waited, Stop> {
        self.wait_for(waiter, at, (deadline != 0).then_some(deadline))
    }

    fn wait_for(
        &mut self,
        waiter: Header,
        at: SlotAddr,
        until: Option<u64>,
    ) -> Result<Waited, Stop> {
        let root = self.thread_root(waiter)?.ok_or(Error::NotConfigured)?;
        self.may_block(waiter)?;
        let (_, cap) = self.named_cap(self.resolve(root, at, Reach::Use)?)?;
        if cap.kind != ObjectType::Notification {
            return Err(Error::WrongKind.into());
        }
        if !has(cap.rights, Rights::READ) {
            return Err(Error::NoRights.into());
        }
        let notification = cap.object;
        let held = notification.signalled(&self.mem)?;
        if held != 0 {
            notification.set_signalled(&mut self.mem, 0)?;
            waiter.set_answer(&mut self.mem, Some(Ok(held)))?;
            return Ok(Waited::Had(held));
        }
        let Some(until) = until else {
            return Err(Error::NotReady.into());
        };
        if until <= self.time {
            return Err(Error::TimedOut.into());
        }
        if until != FOREVER && self.cores.is_none() {
            return Err(Error::BadArgument.into());
        }
        self.may_wait_at(notification)?;
        // The thread that waits there is judged now as it would be at
        // a signal: one that can no longer be served does not keep
        // the place (review finding C-N-1).
        if let Some(other) = notification.waiter(&self.mem, self.keys)? {
            match self.waiter_fit(other, notification) {
                Ok(()) => return Err(Error::AlreadyBound.into()),
                Err(Stop::Refused(why)) => self.cancel_wait(other, why)?,
                Err(fault) => return Err(fault),
            }
        }
        // A thread that waits cannot be relied on to finish a revoke.
        self.give_up(waiter)?;
        notification.set_waiter(&mut self.mem, Some(waiter))?;
        waiter.set_wait(&mut self.mem, Some(Waiting::Notified(notification)))?;
        self.set_one_name(waiter, root, at)?;
        waiter.set_answer(&mut self.mem, None)?;
        self.timer_begin(waiter, until)?;
        Ok(Waited::Waits)
    }

    /// The last capability to a notification is gone: the thread that
    /// waited there is let go, and bits nobody took go with the
    /// object.
    pub(crate) fn detach_notification(&mut self, notification: Header) -> Result<(), Fault> {
        if let Some(waiter) = notification.waiter(&self.mem, self.keys)? {
            self.cancel_wait(waiter, Error::PeerGone)?;
        }
        notification.set_signalled(&mut self.mem, 0)
    }
}
