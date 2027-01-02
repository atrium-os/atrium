//! The message traps (kernel spec §4.1, §6): `Call`, `Send`, `Recv`,
//! `ReplyRecv`, `Signal`, `Wait`, `Yield`.
//!
//! What a receive ends with is told apart here by the bits only the
//! kernel sets, so no cell reads a status word or a header by hand.

use crate::cap::{Cap, Endpoint, Kernel, Notification, Reply};
use crate::memory::Untypeds;
use crate::slots::Slots;
use crate::{judged, Error, Gate, Registers};
use columen_abi::{
    fault, Fault, MessageInfo, SlotAddr, Transfer, Trap, ANSWER_LOST, CAPS_KEPT, FAULT_REPORT,
    NOTIFIED, REPLIED,
};

/// A message to send.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Message<'m> {
    /// The label: the application's own.
    pub label: u16,
    /// The words. Those beyond six go through the message buffer.
    pub words: &'m [u64],
    /// The capabilities it carries and how each travels. Any needs
    /// the message buffer.
    pub caps: &'m [(SlotAddr, Transfer)],
}

impl Message<'_> {
    /// A message of a label and nothing else.
    #[must_use]
    pub const fn empty(label: u16) -> Message<'static> {
        Message {
            label,
            words: &[],
            caps: &[],
        }
    }
}

/// A message that came: a call to serve, or a call's answer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Incoming {
    /// The badge of the capability it was sent through; nought for an
    /// answer.
    pub badge: u64,
    /// The label.
    pub label: u16,
    /// How many words it has. Those beyond six are in the receiver's
    /// message buffer ([`crate::buffer::Buffer::word`]).
    pub words: u8,
    /// How many capabilities came with it, into the slots the
    /// receiver named.
    pub caps: u8,
    /// Its first six words.
    pub first: [u64; 6],
}

impl Incoming {
    /// The message's word `n`, counted from its first, wherever it
    /// came: in a register, or in `k`'s message buffer, where the
    /// next message sent or received writes over it. Nothing beyond
    /// the last.
    #[must_use]
    pub fn word<G: Gate>(&self, k: &Kernel<'_, G>, n: usize) -> Option<u64> {
        if n >= usize::from(self.words) {
            return None;
        }
        match n.checked_sub(self.first.len()) {
            None => self.first.get(n).copied(),
            Some(beyond) => k.buffer.map(|b| b.word(beyond)),
        }
    }
}

/// A thread's fault, as its handler hears of it (kernel spec §4.3a).
/// The thread waits as a caller does; whatever ends its wait, it runs
/// the instruction again.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Report {
    /// The badge of the capability the thread reports through: who.
    pub badge: u64,
    /// What kind of fault, if this crate knows the number.
    pub fault: Option<Fault>,
    /// The number the kernel gave for the kind.
    pub label: u16,
    /// The address of the instruction.
    pub instruction: u64,
    /// The address a page fault was about, or the trap number that is
    /// none.
    pub address: u64,
    /// The processor's error code.
    pub error: u64,
    /// The processor's number for what it raised.
    pub cause: u64,
    /// How many faults the thread has had, this one included.
    pub count: u64,
}

/// What ended a receive.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Heard {
    /// A message. The Reply object the receive brought holds its
    /// caller, if it was a call.
    Message(Incoming),
    /// The bits of the notification the thread is bound to. The Reply
    /// object holds nobody.
    Notified(u64),
    /// A thread's fault. The Reply object holds that thread.
    Fault(Report),
}

/// What a server has after `Recv` or `ReplyRecv`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Served {
    /// What the receive ended with, or why it ended with nothing.
    pub heard: Result<Heard, Error>,
    /// With an error: the answer of this `ReplyRecv` was delivered
    /// and the Reply object is free, so the trap is not to be made
    /// again as it was; go on with `Recv`. Without an error the kernel
    /// says only what did not go whole: with neither this nor
    /// `answer_lost` the answer was delivered whole.
    pub replied: bool,
    /// The caller of the answer just given could not take it as sent
    /// and was let go with the reason; every capability the answer
    /// named is still the server's. Look at this before handling what
    /// was heard.
    pub caps_kept: bool,
    /// The answer just given found nobody: its caller had gone, and
    /// every capability it named is still the server's. Said with an
    /// error and without one, as `caps_kept` is.
    pub answer_lost: bool,
}

impl Served {
    /// What became of the answer of this `ReplyRecv`; nothing if it
    /// was not given: then its caller is still held. Not for a `Recv`,
    /// which gives none.
    #[must_use]
    pub fn handed_over(&self) -> Option<HandedOver> {
        if self.caps_kept {
            Some(HandedOver::Kept)
        } else if self.answer_lost {
            Some(HandedOver::Nobody)
        } else if self.replied || self.heard.is_ok() {
            Some(HandedOver::Whole)
        } else {
            None
        }
    }
}

/// The low half of a status word is the status; the kernel's
/// marks are above it.
const STATUS: u64 = 0xffff_ffff;
const MARKS: u64 = REPLIED | CAPS_KEPT | ANSWER_LOST;
const _: () = assert!(MARKS & STATUS == 0);

fn load<G: Gate>(k: &Kernel<'_, G>, r: &mut Registers, message: &Message<'_>) -> Result<(), Error> {
    let words = u8::try_from(message.words.len()).map_err(|_| Error::TooLong)?;
    let caps = u8::try_from(message.caps.len()).map_err(|_| Error::TooLong)?;
    let info = MessageInfo::new(message.label, words, caps).ok_or(Error::TooLong)?;
    let registers = r.words.len();
    let beyond = message.words.get(registers..).unwrap_or(&[]);
    if !beyond.is_empty() || caps != 0 {
        let buffer = k.buffer.ok_or(Error::NoBuffer)?;
        buffer.put_words(beyond)?;
        buffer.give(message.caps)?;
    }
    for (to, word) in r.words.iter_mut().zip(message.words) {
        *to = *word;
    }
    r.info = info.raw();
    Ok(())
}

fn incoming(r: &Registers) -> Result<Incoming, Error> {
    let info = MessageInfo::from_raw(r.info).ok_or(Error::BadAnswer(r.info))?;
    Ok(Incoming {
        badge: r.capability,
        label: info.label(),
        words: info.words(),
        caps: info.caps(),
        first: r.words,
    })
}

fn heard(r: &Registers) -> Result<Heard, Error> {
    if r.info & NOTIFIED != 0 {
        // `columen_abi::NOTIFIED`: "there are no words", no label and
        // no capability, so the header is the mark alone; the bits
        // are where a badge would be.
        if r.info != NOTIFIED {
            return Err(Error::BadAnswer(r.info));
        }
        return Ok(Heard::Notified(r.capability));
    }
    if r.info & FAULT_REPORT != 0 {
        let info = MessageInfo::from_raw(r.info & !FAULT_REPORT).ok_or(Error::BadAnswer(r.info))?;
        if info.words() != fault::WORDS || info.caps() != 0 {
            return Err(Error::BadAnswer(r.info));
        }
        let word = |n: usize| r.words.get(n).copied().unwrap_or(0);
        return Ok(Heard::Fault(Report {
            badge: r.capability,
            fault: Fault::from_raw(info.label()),
            label: info.label(),
            instruction: word(fault::INSTRUCTION),
            address: word(fault::ADDRESS),
            error: word(fault::ERROR),
            cause: word(fault::CAUSE),
            count: word(fault::COUNT),
        }));
    }
    incoming(r).map(Heard::Message)
}

fn served(r: &Registers) -> Served {
    let marks = r.trap & !STATUS;
    let known = marks & !MARKS == 0;
    Served {
        heard: if known {
            judged(r.trap & STATUS).and_then(|()| heard(r))
        } else {
            Err(Error::Unknown(r.trap))
        },
        replied: known && marks & REPLIED != 0,
        // Said even beside a mark this crate does not know: a server
        // that stops there still learns its slots hold the gift.
        caps_kept: marks & CAPS_KEPT != 0,
        answer_lost: marks & ANSWER_LOST != 0,
    }
}

/// `Call` on an endpoint: send and wait for the answer until the
/// time counter reaches `deadline` ([`columen_abi::FOREVER`] for no
/// deadline).
///
/// # Errors
/// [`Error::TooLong`] or [`Error::NoBuffer`] before any trap; the
/// kernel's. After `TimedOut`, `Cancelled` or `PeerGone` a capability
/// that was given away and taken stays the server's.
pub fn call<G: Gate>(
    k: &Kernel<'_, G>,
    endpoint: Cap<Endpoint>,
    message: &Message<'_>,
    deadline: u64,
) -> Result<Incoming, Error> {
    let mut r = Registers::of(Trap::Call);
    r.capability = endpoint.slot().raw();
    r.timeout = deadline;
    load(k, &mut r, message)?;
    k.gate.enter(&mut r);
    judged(r.trap)?;
    incoming(&r)
}

/// `Send`: deliver only if a receiver is waiting.
///
/// # Errors
/// As [`call`]; `NotReady` if nobody waits.
pub fn send<G: Gate>(
    k: &Kernel<'_, G>,
    endpoint: Cap<Endpoint>,
    message: &Message<'_>,
) -> Result<(), Error> {
    let mut r = Registers::of(Trap::Send);
    r.capability = endpoint.slot().raw();
    load(k, &mut r, message)?;
    k.gate.enter(&mut r);
    judged(r.trap)
}

/// `Recv`: wait at `endpoint` for a message, or for the thread's
/// bound notification, with `reply` to hold the caller.
pub fn recv<G: Gate>(
    k: &Kernel<'_, G>,
    endpoint: Cap<Endpoint>,
    reply: Cap<Reply>,
    deadline: u64,
) -> Served {
    let mut r = Registers::of(Trap::Recv);
    r.capability = endpoint.slot().raw();
    r.second = reply.slot().raw();
    r.timeout = deadline;
    k.gate.enter(&mut r);
    served(&r)
}

/// `ReplyRecv`: answer the caller `reply` holds with `answer`, then
/// wait at `endpoint` with the same Reply object.
///
/// # Errors
/// [`Error::TooLong`] or [`Error::NoBuffer`], before any trap. What
/// the kernel says is in the [`Served`].
pub fn reply_recv<G: Gate>(
    k: &Kernel<'_, G>,
    reply: Cap<Reply>,
    endpoint: Cap<Endpoint>,
    answer: &Message<'_>,
    deadline: u64,
) -> Result<Served, Error> {
    let mut r = Registers::of(Trap::ReplyRecv);
    r.capability = reply.slot().raw();
    r.second = endpoint.slot().raw();
    r.timeout = deadline;
    load(k, &mut r, answer)?;
    k.gate.enter(&mut r);
    Ok(served(&r))
}

/// What became of an answer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HandedOver {
    /// The caller has it, with every capability in it.
    Whole,
    /// The caller could not take it as sent and was let go with the
    /// reason. Its capabilities are still the server's.
    Kept,
    /// The caller had gone. Its capabilities are still the server's.
    Nobody,
}

/// An endpoint at which nothing is ever heard: the capability its
/// maker has is the only one. It does not say its slot, so there is
/// no way to copy it, give it away or make it a fault endpoint.
pub struct Nobody(Cap<Endpoint>);

impl Nobody {
    /// Make one, from memory that is the caller's for good: without
    /// it [`hand_over`] can hand nothing over.
    ///
    /// # Errors
    /// As [`Untypeds::make`].
    pub fn make<G: Gate, const N: usize, const S: usize>(
        k: &Kernel<'_, G>,
        memory: &Untypeds<N>,
        slots: &mut Slots<S>,
    ) -> Result<Nobody, Error> {
        memory.make(k, slots, 0).map(Nobody)
    }
}

/// Answer the caller `reply` holds, wait for nobody, and say what
/// became of the answer: for one that hands over a capability, after
/// which the server has to know whether it did before it waits again.
///
/// A server that runs on its callers' time does this on its own, since
/// the answer gave the caller's back. If it can wait for the outcome
/// until the next request, [`reply_recv`] and [`Served::handed_over`]
/// cost it nothing of its own.
///
/// There is no trap that only answers, and what became of the answer
/// of a `ReplyRecv` comes with whatever its receive ends with, which
/// may be long after. So this receives, without waiting, at
/// [`Nobody`]. That always ends in an error, and beside it the kernel
/// says how the answer went. The error itself says nothing of the
/// answer: it is `NotReady`, or `NotConfigured` for a server that ran
/// on its caller's time and has none of its own left when the answer
/// has given that back.
///
/// But whoever listens to a notification hears it with *any* receive,
/// this one too, and then its bits are gone: they are added to `rang`,
/// and the server has to look at that before it waits again. One that
/// listens to none has nothing there.
///
/// # Errors
/// [`Error::TooLong`] or [`Error::NoBuffer`], before any trap; the
/// kernel's, for an answer it refused. The caller is still held.
/// [`Error::Unknown`] for a mark this crate does not know;
/// [`Error::BadAnswer`] if something was heard, which cannot be.
pub fn hand_over<G: Gate>(
    k: &Kernel<'_, G>,
    reply: Cap<Reply>,
    nobody: &Nobody,
    answer: &Message<'_>,
    rang: &mut u64,
) -> Result<HandedOver, Error> {
    let served = reply_recv(k, reply, nobody.0, answer, columen_abi::NO_WAIT)?;
    match served.heard {
        Ok(Heard::Notified(bits)) => {
            *rang |= bits;
            served.handed_over().ok_or(Error::BadAnswer(bits))
        }
        Ok(_) => Err(Error::BadAnswer(0)),
        Err(e @ Error::Unknown(_)) => Err(e),
        Err(e) => served.handed_over().ok_or(e),
    }
}

/// `Signal`: OR the bits the capability's badge names into the
/// notification and wake the thread waiting there.
///
/// # Errors
/// The kernel's.
pub fn signal<G: Gate>(k: &Kernel<'_, G>, notification: Cap<Notification>) -> Result<(), Error> {
    let mut r = Registers::of(Trap::Signal);
    r.capability = notification.slot().raw();
    k.gate.enter(&mut r);
    judged(r.trap)
}

/// `Wait`: the notification's bits, which are cleared, once there
/// are any or `deadline` has come.
///
/// # Errors
/// The kernel's; `TimedOut` at the deadline, `NotReady` for a
/// deadline of nought with no bits there.
pub fn wait<G: Gate>(
    k: &Kernel<'_, G>,
    notification: Cap<Notification>,
    deadline: u64,
) -> Result<u64, Error> {
    let mut r = Registers::of(Trap::Wait);
    r.capability = notification.slot().raw();
    r.timeout = deadline;
    k.gate.enter(&mut r);
    judged(r.trap)?;
    Ok(r.capability)
}

/// `Yield`: give up the rest of the budget's slice.
pub fn yield_now<G: Gate>(k: &Kernel<'_, G>) {
    let mut r = Registers::of(Trap::Yield);
    k.gate.enter(&mut r);
}
